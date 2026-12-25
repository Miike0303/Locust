//! Opening a game again after its translation went to a copy or to files of its own.

use std::{fs, path::PathBuf, sync::Arc};

use locust_core::{
    backup::{BackupEntry, BackupManager},
    database::{Database, RecordedBackup},
    extraction::{inject_direct, FormatRegistry, MultiLangInjector},
    injection_transaction::write_files_and_record_under_lock,
    models::OutputMode,
    patch::GameLock,
    project::{
        open_project, preflight_project_open, update_project, GameUpdate, ProjectOpenPreflight,
    },
};
use locust_formats::renpy::RenPyPlugin;

struct Fixture {
    temp: tempfile::TempDir,
    game: PathBuf,
    registry: Arc<FormatRegistry>,
    db: Arc<Database>,
}

impl Fixture {
    async fn new() -> Self {
        let temp = tempfile::tempdir().unwrap();
        let game = temp.path().join("novel");
        fs::create_dir_all(game.join("game")).unwrap();
        fs::write(
            game.join("game/script.rpy"),
            "label start:\n    \"It is morning.\"\n",
        )
        .unwrap();
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(RenPyPlugin::new()));
        let fixture = Self {
            temp,
            game,
            registry: Arc::new(registry),
            db: Arc::new(Database::open_in_memory().unwrap()),
        };
        open_project(&fixture.db, &fixture.registry, &fixture.game, None).unwrap();
        fixture.translate("Es de mañana.").await;
        fixture
    }

    async fn translate(&self, text: &str) {
        let saved = self.db.save_translation("script.rpy#2", text, "test");
        assert!(saved.await.unwrap());
    }

    fn backups(&self) -> BackupManager {
        BackupManager::new(self.temp.path().join("backups"))
    }

    async fn inject(&self, mode: OutputMode) {
        let injector = MultiLangInjector::new(
            self.registry.clone(),
            self.db.clone(),
            Arc::new(self.backups()),
        );
        let output = (mode == OutputMode::Replace).then(|| self.temp.path().join("out"));
        let (progress, _events) = tokio::sync::mpsc::channel(64);
        let report = injector
            .inject(
                &self.game,
                "renpy",
                mode,
                vec!["es".into()],
                output,
                progress,
            )
            .await
            .unwrap();
        assert!(report.languages_failed.is_empty(), "{report:?}");
    }

    fn direct(&self) -> String {
        let (registry, backups) = (&self.registry, self.backups());
        let languages = ["es".into()];
        inject_direct(
            registry, &self.db, &backups, &self.game, "renpy", &languages,
        )
        .unwrap()
        .backup_id
    }

    /// What the registration of a language in RPG Maker does.
    fn register(&self, rel: &str, written: &[u8]) -> BackupEntry {
        let store = self.backups();
        let backup = store.create_backup(&self.game).unwrap();
        let recording = self.db.get_injection(Some("es")).unwrap().unwrap();
        let lock = GameLock::acquire(&self.game).unwrap();
        write_files_and_record_under_lock(
            &lock,
            &[(PathBuf::from(rel), written.to_vec())],
            "register-language",
            |_| Ok(()),
            || {
                let backup = RecordedBackup {
                    id: backup.id.clone(),
                    source_path: backup.source_path.clone(),
                    storage_root: Some(store.root().to_owned()),
                };
                let files = [self.game.join(rel)];
                self.db
                    .extend_injection_with_registration_backup(&recording, &files, &backup)
            },
        )
        .unwrap();
        backup
    }

    fn assert_asks(&self, step: &str) {
        let preflight = self.preflight();
        assert!(
            matches!(preflight, ProjectOpenPreflight::NeedsAttention { .. }),
            "{step}: {preflight:?}"
        );
    }

    fn preflight(&self) -> ProjectOpenPreflight {
        preflight_project_open(&self.registry, &self.game, None).unwrap()
    }

    fn assert_opens(&self, step: &str) {
        let preflight = self.preflight();
        assert!(
            matches!(preflight, ProjectOpenPreflight::Extract),
            "{step}: {preflight:?}"
        );
    }
}

#[tokio::test]
async fn a_game_with_a_translated_copy_opens_without_a_warning() {
    let fixture = Fixture::new().await;
    fixture.assert_opens("before");
    fixture.inject(OutputMode::Replace).await;
    fixture.assert_opens("after the copy");
}

#[tokio::test]
async fn a_folder_that_holds_the_translated_copy_itself_still_asks() {
    let fixture = Fixture::new().await;
    fixture.inject(OutputMode::Replace).await;
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    for file in &recording.files {
        let target = fixture.game.join(&file.rel);
        fs::create_dir_all(target.parent().unwrap()).unwrap();
        fs::copy(recording.root.join(&file.rel), target).unwrap();
    }
    let preflight = fixture.preflight();
    assert!(
        matches!(preflight, ProjectOpenPreflight::NeedsAttention { .. }),
        "translated text must not become the text of the game: {preflight:?}"
    );
}

#[tokio::test]
async fn a_folder_with_only_one_file_of_the_translated_copy_asks_too() {
    let fixture = Fixture::new().await;
    fs::write(
        fixture.game.join("game/other.rpy"),
        "label other:\n    \"It is night.\"\n",
    )
    .unwrap();
    open_project(&fixture.db, &fixture.registry, &fixture.game, None).unwrap();
    let saved = fixture
        .db
        .save_translation("other.rpy#2", "Es de noche.", "test");
    assert!(saved.await.unwrap());
    fixture.inject(OutputMode::Replace).await;
    fixture.assert_opens("with the originals");
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    assert_eq!(recording.files.len(), 2);
    let copied = recording.root.join("game/other.rpy");
    fs::copy(copied, fixture.game.join("game/other.rpy")).unwrap();
    fixture.assert_asks("with one translated script");
}

/// The project has the copy under one language and the injection under another.
#[tokio::test]
async fn an_injection_equal_to_a_translated_copy_can_still_be_continued() {
    let fixture = Fixture::new().await;
    fixture.inject(OutputMode::Replace).await;
    let copy = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    fixture.direct();
    // The copy also has a file that the game does not.
    let other = copy.root.join("game/other.rpy");
    fs::write(&other, "label other:\n").unwrap();
    let files = copy.files.iter().map(|file| copy.root.join(&file.rel));
    let files: Vec<_> = files.chain([other]).collect();
    fixture
        .db
        .record_injection(Some("es-MX"), &copy.root, &files)
        .unwrap();
    let preflight = fixture.preflight();
    assert!(
        matches!(preflight, ProjectOpenPreflight::ResumeAvailable { .. }),
        "{preflight:?}"
    );
}

#[tokio::test]
async fn a_game_with_a_language_added_to_it_opens_without_a_warning() {
    let fixture = Fixture::new().await;
    fixture.inject(OutputMode::Add).await;
    fixture.assert_opens("after the first time");
    // The second time replaces files that the first one created.
    fixture.translate("Ya es de mañana.").await;
    fixture.inject(OutputMode::Add).await;
    fixture.assert_opens("after the second time");
}

#[tokio::test]
async fn a_game_with_its_new_language_in_the_menu_opens_without_a_warning() {
    let fixture = Fixture::new().await;
    fs::write(
        fixture.game.join("game/options.rpy"),
        "define config.version = \"1\"\n",
    )
    .unwrap();
    fixture.inject(OutputMode::Add).await;
    let backup = fixture.register("game/options.rpy", b"define config.version = \"2\"\n");
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    assert!(recording
        .files
        .iter()
        .any(|file| file.rel == "game/options.rpy"));
    fixture.assert_opens("after the registration");

    // Its content is Locust's own when a backup is restored.
    let preview = fixture.backups().preview_restore(&backup.id).unwrap();
    assert!(!preview.replaced.is_empty());
    assert!(preview.changed_outside.is_empty(), "{preview:?}");
}

#[tokio::test]
async fn a_game_whose_direct_translation_was_undone_opens_without_a_warning() {
    let fixture = Fixture::new().await;
    let backup = fixture.direct();
    fixture.backups().restore(&backup).unwrap();
    fixture.assert_opens("after undoing the only one");

    // Undoing the second of two leaves the first in the game.
    fixture.direct();
    fixture.translate("Ya es de mañana.").await;
    let backup = fixture.direct();
    fixture.backups().restore(&backup).unwrap();
    let preflight = fixture.preflight();
    assert!(
        matches!(preflight, ProjectOpenPreflight::ResumeAvailable { .. }),
        "{preflight:?}"
    );
}

#[tokio::test]
async fn an_earlier_translation_is_not_taken_for_the_original_game() {
    let fixture = Fixture::new().await;
    let first = fixture.direct();
    let script = fixture.game.join("game/script.rpy");
    let translated = fs::read(&script).unwrap();
    fixture.translate("Ya es de mañana.").await;
    fixture.direct();
    fixture.backups().restore(&first).unwrap();
    fixture.assert_opens("after going back to the original");
    // As a patch of the first translation does.
    fs::write(&script, translated).unwrap();
    fixture.assert_asks("with the first translation");
}

#[tokio::test]
async fn a_language_registered_over_a_translated_file_still_asks() {
    let fixture = Fixture::new().await;
    fixture.direct();
    let script = fixture.game.join("game/script.rpy");
    let mut registered = fs::read(&script).unwrap();
    registered.extend(b"# menu\n");
    fixture.register("game/script.rpy", &registered);
    let backup = fixture.backups().create_backup(&fixture.game).unwrap();
    fixture.backups().restore(&backup.id).unwrap();
    assert_eq!(fs::read(&script).unwrap(), registered);
    fixture.assert_asks("with the translated menu");
}

#[tokio::test]
async fn a_new_version_in_place_of_the_folder_opens_without_a_warning() {
    let fixture = Fixture::new().await;
    fixture.direct();
    fs::rename(&fixture.game, fixture.temp.path().join("old")).unwrap();
    fs::create_dir_all(fixture.game.join("game")).unwrap();
    let script = "label start:\n    \"It is morning.\"\n    \"It is noon.\"\n";
    fs::write(fixture.game.join("game/script.rpy"), script).unwrap();
    fixture.assert_opens("after the new version");
}

/// The folder has another name and the new version is over the old one. The
/// added language is still there and can be packed.
#[tokio::test]
async fn an_update_of_a_renamed_folder_keeps_its_added_language() {
    let fixture = Fixture::new().await;
    fixture.inject(OutputMode::Add).await;
    let before = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    let new_game = fixture.temp.path().join("novel 2");
    fs::rename(&fixture.game, &new_game).unwrap();
    let script = "label start:\n    \"It is morning.\"\n    \"It is noon.\"\n";
    fs::write(new_game.join("game/script.rpy"), script).unwrap();

    let updated = Database::open_in_memory().unwrap();
    let update = GameUpdate {
        database_path: &fixture.db.path(),
        old_game: &fixture.game,
        new_game: &new_game,
        format_id: "renpy",
    };
    update_project(&updated, &fixture.registry, &update).unwrap();
    let after = updated.get_injection(Some("es")).unwrap().unwrap();
    assert_eq!(after.root, new_game);
    assert_eq!(after.files.len(), before.files.len());
}

#[tokio::test]
async fn a_copy_of_an_updated_game_is_not_sent_to_the_old_backup() {
    let fixture = Fixture::new().await;
    fixture.direct();
    let refusal = || async {
        let injector = MultiLangInjector::new(
            fixture.registry.clone(),
            fixture.db.clone(),
            Arc::new(fixture.backups()),
        );
        let (progress, _events) = tokio::sync::mpsc::channel(64);
        let languages = vec!["es".into()];
        let output = Some(fixture.temp.path().join("out"));
        let mode = OutputMode::Replace;
        injector
            .inject(&fixture.game, "renpy", mode, languages, output, progress)
            .await
            .unwrap_err()
            .to_string()
    };
    let error = refusal().await;
    assert!(error.contains("still owned by a Direct"), "{error}");
    let script = "label start:\n    \"It is noon.\"\n";
    fs::write(fixture.game.join("game/script.rpy"), script).unwrap();
    let error = refusal().await;
    assert!(error.contains("move the whole folder away"), "{error}");
    assert!(!error.contains("restore-backup"), "{error}");
}

#[tokio::test]
async fn a_direct_translation_is_still_checked_when_a_language_was_added_before() {
    let fixture = Fixture::new().await;
    fixture.inject(OutputMode::Add).await;
    fixture.direct();
    let preflight = fixture.preflight();
    assert!(
        !matches!(preflight, ProjectOpenPreflight::Extract),
        "{preflight:?}"
    );
}
