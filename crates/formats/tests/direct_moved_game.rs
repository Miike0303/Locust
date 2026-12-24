//! A game folder translated in place keeps working after the user moves it.

use std::{fs, path::Path};

use locust_core::{
    backup::BackupManager,
    database::{Database, EntryFilter},
    extraction::{inject_direct, FormatRegistry},
    injection_transaction,
    models::StringStatus,
    project::{
        open_project, open_verified_saved_project, preflight_project_open, ProjectOpenPreflight,
    },
};
use locust_formats::rpgmaker_mv::RpgMakerMvPlugin;
use serde_json::json;

const FORMAT: &str = "rpgmaker-mv";

struct Fixture {
    temp: tempfile::TempDir,
    registry: FormatRegistry,
    backups: BackupManager,
}

impl Fixture {
    /// `old/hero` translated in place with the project database next to it.
    fn translated() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let game = temp.path().join("old/hero");
        fs::create_dir_all(game.join("www/data")).unwrap();
        fs::write(
            game.join("www/data/Actors.json"),
            json!([null, {"id": 1, "name": "勇者", "profile": "旅人"}]).to_string(),
        )
        .unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(RpgMakerMvPlugin::new()));
        let backups = BackupManager::new(temp.path().join("backups"));
        let fixture = Self {
            temp,
            registry,
            backups,
        };
        let db = Database::open_in_memory().unwrap();
        let opened = open_project(&db, &fixture.registry, &game, Some(FORMAT)).unwrap();
        assert_eq!(opened.database_path, fixture.path("old/hero.locust.db"));
        translate(&db, "first");
        fixture.inject(&db, &game);
        assert!(actors(&game).contains("first"));
        fixture
    }

    fn path(&self, relative: &str) -> std::path::PathBuf {
        self.temp.path().join(relative)
    }

    fn inject(&self, db: &Database, game: &Path) {
        let report = inject_direct(
            &self.registry,
            db,
            &self.backups,
            game,
            FORMAT,
            &["es".into()],
        )
        .unwrap();
        assert_eq!(report.strings_written, 2);
    }

    fn relocate(&self, from: &str, to: &str) {
        fs::create_dir_all(self.path(to)).unwrap();
        for name in ["hero", "hero.locust.db"] {
            fs::rename(self.path(from).join(name), self.path(to).join(name)).unwrap();
        }
    }
}

fn translate(db: &Database, text: &str) {
    let mut rows = db.get_entries(&EntryFilter::default()).unwrap();
    assert_eq!(rows.len(), 2);
    for row in &mut rows {
        row.translation = Some(format!("{text} {}", row.id));
        row.status = StringStatus::Translated;
    }
    db.save_entries(&rows).unwrap();
}

fn actors(game: &Path) -> String {
    fs::read_to_string(game.join("www/data/Actors.json")).unwrap()
}

#[test]
fn a_moved_game_resumes_and_can_be_translated_again() {
    let fixture = Fixture::translated();
    // Twice: the second move starts from a folder that already followed one.
    for (from, to, text) in [("old", "new", "second"), ("new", "newer", "third")] {
        fixture.relocate(from, to);
        let game = fixture.path(to).join("hero");
        let saved = fixture.path(to).join("hero.locust.db");

        match preflight_project_open(&fixture.registry, &game, None).unwrap() {
            ProjectOpenPreflight::ResumeAvailable {
                database_path,
                project_path,
                format_id,
            } => {
                assert_eq!(database_path, saved);
                assert_eq!(project_path, game);
                assert_eq!(format_id, FORMAT);
            }
            other => panic!("{other:?}"),
        }
        let live = Database::open_in_memory().unwrap();
        open_verified_saved_project(&live, &fixture.registry, &saved, &game, FORMAT).unwrap();
        for row in live.get_entries(&EntryFilter::default()).unwrap() {
            assert!(row.translation.is_some());
            assert!(row.file_path.starts_with(&game), "{:?}", row.file_path);
        }
        let recording = live.get_injection(Some("es")).unwrap().unwrap();
        assert_eq!(recording.root, game);

        translate(&live, text);
        fixture.inject(&live, &game);
        let written = actors(&game);
        assert_eq!(written.matches(text).count(), 2, "{written}");
        assert!(!written.contains("first"), "{written}");
        let status = injection_transaction::status(&game).unwrap();
        assert!(status.pending.is_none());
        assert!(!status.applied.is_empty());
    }
}

/// The folder names of two games can change places. The backup of one must not
/// be written over the other.
#[test]
fn a_backup_is_not_restored_over_another_game_in_its_place() {
    let fixture = Fixture::translated();
    let backup = fixture.backups.list_backups().unwrap().remove(0);
    fixture.relocate("old", "aside");

    let other = fixture.path("new/hero");
    fs::create_dir_all(other.join("www/data")).unwrap();
    fs::write(
        other.join("www/data/Actors.json"),
        json!([null, {"id": 1, "name": "other", "profile": "game"}]).to_string(),
    )
    .unwrap();
    let db = Database::open_in_memory().unwrap();
    open_project(&db, &fixture.registry, &other, Some(FORMAT)).unwrap();
    translate(&db, "second");
    fixture.inject(&db, &other);
    drop(db);
    fixture.relocate("new", "old");
    let game = fixture.path("old/hero");
    let before = actors(&game);
    let error = fixture.backups.restore(&backup.id).unwrap_err().to_string();
    assert!(error.contains("another game"), "{error}");
    assert_eq!(actors(&game), before);
}

/// The store of a moved game still names the first folder.
#[test]
fn a_backup_made_after_a_move_can_be_restored() {
    let fixture = Fixture::translated();
    let first = fixture.backups.list_backups().unwrap().remove(0);
    fixture.relocate("old", "new");
    let game = fixture.path("new/hero");
    let before = actors(&game);
    let live = Database::open_in_memory().unwrap();
    let saved = fixture.path("new/hero.locust.db");
    open_verified_saved_project(&live, &fixture.registry, &saved, &game, FORMAT).unwrap();
    translate(&live, "second");
    fixture.inject(&live, &game);
    let mut backups = fixture.backups.list_backups().unwrap();
    backups.retain(|backup| backup.id != first.id);
    fixture.backups.restore(&backups[0].id).unwrap();
    assert_eq!(actors(&game), before);
}

#[test]
fn a_recording_stays_with_the_folder_it_names_while_that_exists() {
    let fixture = Fixture::translated();
    fixture.relocate("old", "new");
    // Another copy of the translated game is still where the recording says.
    fs::create_dir_all(fixture.path("old/hero")).unwrap();
    assert!(matches!(
        preflight_project_open(&fixture.registry, &fixture.path("new/hero"), None).unwrap(),
        ProjectOpenPreflight::NeedsAttention { .. }
    ));
}

#[test]
fn a_recording_does_not_follow_a_folder_with_other_files() {
    let fixture = Fixture::translated();
    fixture.relocate("old", "new");
    let game = fixture.path("new/hero");
    fs::write(
        game.join("www/data/Actors.json"),
        json!([null, {"id": 1, "name": "other", "profile": "game"}]).to_string(),
    )
    .unwrap();
    assert!(matches!(
        preflight_project_open(&fixture.registry, &game, None).unwrap(),
        ProjectOpenPreflight::NeedsAttention { .. }
    ));
    let live = Database::open_in_memory().unwrap();
    let saved = fixture.path("new/hero.locust.db");
    open_verified_saved_project(&live, &fixture.registry, &saved, &game, FORMAT).unwrap_err();
    let recording = Database::open(&saved)
        .unwrap()
        .get_injection(Some("es"))
        .unwrap()
        .unwrap();
    assert_ne!(recording.root, game);
}
