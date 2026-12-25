use locust_core::{
    backup::BackupManager,
    database::{sha256_file, sha256_hex, Database},
    error::Result,
    extraction::{
        inject_direct, DirectInjectReport, FormatPlugin, FormatRegistry, InjectionReport,
    },
    models::{StringEntry, StringStatus},
    patch::{pack_with_pristine_backup, verify, PackOptions, VerificationOutcome},
};
use std::{fs, path::Path};

struct SourceMatchWriter;

impl FormatPlugin for SourceMatchWriter {
    fn id(&self) -> &str {
        "source-match"
    }
    fn name(&self) -> &str {
        self.id()
    }
    fn supported_extensions(&self) -> &[&str] {
        &["html"]
    }
    fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
        Ok(Vec::new())
    }
    fn inject(&self, _: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        let mut files = Vec::new();
        for entry in entries {
            if let Some(translation) = &entry.translation {
                if fs::read(&entry.file_path)? == entry.source.as_bytes() {
                    fs::write(&entry.file_path, translation)?;
                    files.push(entry.file_path.clone());
                }
            }
        }
        Ok(InjectionReport {
            files_modified: files.len(),
            strings_written: files.len(),
            strings_skipped: entries.len() - files.len(),
            files_written: files,
            warnings: Vec::new(),
            skip_reasons: Default::default(),
        })
    }
}

struct Fixture {
    db: Database,
    manager: BackupManager,
    root: tempfile::TempDir,
}

impl Fixture {
    fn new() -> Self {
        // Host temp storage; the project database must not be backed up/restored
        // with the game or restoring it would hide the stale-recording defect.
        let root = tempfile::tempdir().unwrap();
        fs::create_dir(root.path().join("game")).unwrap();
        fs::write(root.path().join("game/one.html"), b"ONE").unwrap();
        fs::write(root.path().join("game/two.html"), b"TWO").unwrap();
        let fixture = Self {
            db: Database::open(&root.path().join("project.db")).unwrap(),
            manager: BackupManager::new(root.path().join("backups")),
            root,
        };
        fixture.translate("one", "ONE", "Uno");
        fixture.translate("two", "TWO", "Dos");
        fixture
    }

    fn translate(&self, id: &str, source: &str, translation: &str) {
        let mut entry = StringEntry::new(id, source, format!("{id}.html").into());
        entry.translation = Some(translation.into());
        entry.status = StringStatus::Translated;
        self.db.save_entries(&[entry]).unwrap();
    }

    fn inject(&self) -> Result<DirectInjectReport> {
        self.inject_into("game")
    }

    fn inject_into(&self, folder: &str) -> Result<DirectInjectReport> {
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(SourceMatchWriter));
        inject_direct(
            &registry,
            &self.db,
            &self.manager,
            &self.root.path().join(folder),
            "source-match",
            &["es".into()],
        )
    }

    fn assert_refused_at(&self, file: &str) {
        let before = self.db.get_injection(Some("es")).unwrap();
        let backups = self.manager.list_backups().unwrap().len();
        let error = self.inject().unwrap_err().to_string();
        assert!(
            error.contains(&format!(
                "previously injected file \"{file}\" no longer matches its recorded hash/size"
            )),
            "{error}"
        );
        assert_eq!(self.db.get_injection(Some("es")).unwrap(), before);
        assert_eq!(self.manager.list_backups().unwrap().len(), backups);
    }
}

#[test]
fn direct_after_verified_restore_records_new_output_and_pristine_baseline() {
    let fixture = Fixture::new();
    let first = fixture.inject().unwrap();
    let before = fixture.db.get_injection(Some("es")).unwrap();
    fixture.manager.restore(&first.backup_id).unwrap();
    assert_eq!(fixture.db.get_injection(Some("es")).unwrap(), before);
    assert_eq!(
        fs::read(fixture.root.path().join("game/one.html")).unwrap(),
        b"ONE"
    );
    fixture.translate("one", "ONE", "Primero");

    let second = fixture
        .inject()
        .expect("Direct must accept verified restored originals");
    assert_eq!(second.files_modified, 2);
    assert_ne!(first.backup_id, second.backup_id);
    assert_eq!(second.pristine_backup_id.as_ref(), Some(&second.backup_id));
    assert_eq!(
        fs::read(fixture.root.path().join("game/one.html")).unwrap(),
        b"Primero"
    );
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    assert_eq!(recording.files.len(), 2);
    for file in &recording.files {
        assert_eq!(
            sha256_file(&recording.root.join(&file.rel)).unwrap(),
            (file.hash.clone(), file.size)
        );
    }
}

/// The player moved the old folder away and put the new version in its place.
fn install_new_version(fixture: &Fixture, one: &[u8], two: Option<&[u8]>) {
    let game = fixture.root.path().join("game");
    fs::rename(&game, fixture.root.path().join("old version")).unwrap();
    fs::create_dir(&game).unwrap();
    fs::write(game.join("one.html"), one).unwrap();
    if let Some(two) = two {
        fs::write(game.join("two.html"), two).unwrap();
    }
}

#[test]
fn direct_accepts_a_new_version_in_a_new_folder_as_the_original() {
    let fixture = Fixture::new();
    let first = fixture.inject().unwrap();
    install_new_version(&fixture, b"ONE", Some(b"NEW TWO"));
    fixture.translate("two", "NEW TWO", "Dos nuevo");

    let second = fixture
        .inject()
        .expect("the folder holds nothing of the earlier injection");
    let game = fixture.root.path().join("game");
    assert_eq!(fs::read(game.join("one.html")).unwrap(), b"Uno");
    assert_eq!(fs::read(game.join("two.html")).unwrap(), b"Dos nuevo");
    assert_ne!(first.backup_id, second.backup_id);
    assert_eq!(second.pristine_backup_id.as_ref(), Some(&second.backup_id));
    // The project now knows the new files, and the undo gives the new version back.
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    assert_eq!(recording.files.len(), 2);
    assert_eq!(
        recording.pristine_backup.map(|backup| backup.id),
        Some(second.backup_id.clone())
    );
    fixture.manager.restore(&second.backup_id).unwrap();
    assert_eq!(fs::read(game.join("one.html")).unwrap(), b"ONE");
    assert_eq!(fs::read(game.join("two.html")).unwrap(), b"NEW TWO");
}

#[test]
fn direct_accepts_a_new_version_without_one_of_the_files() {
    let fixture = Fixture::new();
    fixture.inject().unwrap();
    install_new_version(&fixture, b"ONE", None);
    let row = StringEntry::new("one", "ONE", "one.html".into());
    fixture
        .db
        .merge_extraction("source-match", &[row], true, true)
        .unwrap();
    fixture
        .inject()
        .expect("a removed file is not a changed one");
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    assert_eq!(recording.files.len(), 1);
}

#[test]
fn direct_never_takes_an_edited_translated_copy_as_the_original() {
    let fixture = Fixture::new();
    fixture.inject().unwrap();
    let first = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    // A translated copy has no history, and its backup is of the game.
    let copy = fixture.root.path().join("copy");
    fs::create_dir(&copy).unwrap();
    let files = [copy.join("one.html"), copy.join("two.html")];
    for file in &files {
        fs::write(file, "translated").unwrap();
    }
    let backup = first.pristine_backup.as_ref();
    fixture
        .db
        .record_injection_with_backup(Some("es"), &copy, &files, backup)
        .unwrap();
    for file in &files {
        fs::write(file, "translated and corrected").unwrap();
    }
    let before = fixture.db.get_injection(Some("es")).unwrap();
    let error = fixture.inject_into("copy").unwrap_err().to_string();
    assert!(error.contains("no longer matches its recorded"), "{error}");
    assert_eq!(fixture.db.get_injection(Some("es")).unwrap(), before);
}

#[test]
fn direct_refuses_a_new_folder_with_an_installed_patch() {
    let fixture = Fixture::new();
    fixture.inject().unwrap();
    install_new_version(&fixture, b"ONE", Some(b"NEW TWO"));
    fs::create_dir(fixture.root.path().join("game/.locust")).unwrap();
    fixture.assert_refused_at("one.html");
}

#[test]
fn direct_refuses_a_new_folder_that_still_holds_injected_text() {
    let fixture = Fixture::new();
    fixture.inject().unwrap();
    install_new_version(&fixture, b"ONE", Some(b"Dos"));
    fixture.assert_refused_at("one.html");
    assert_eq!(
        fs::read(fixture.root.path().join("game/one.html")).unwrap(),
        b"ONE"
    );
}

#[test]
fn direct_after_restore_recording_packs_against_restored_originals() {
    let fixture = Fixture::new();
    let first = fixture.inject().unwrap();
    fixture.manager.restore(&first.backup_id).unwrap();
    fixture.translate("one", "ONE", "Primero");
    fixture
        .inject()
        .expect("second Direct must succeed before packing");
    let output = fixture.root.path().join("patch.zip");
    let report = pack_with_pristine_backup(
        &fixture.db,
        PackOptions {
            game: None,
            game_path: fixture.root.path().join("game"),
            lang: Some("es".into()),
            output: output.clone(),
            pristine: None,
            engine: Some("source-match".into()),
            project: fixture.root.path().join("project.db"),
            require_pristine: true,
        },
        &fixture.manager,
        None,
        true,
    )
    .unwrap();
    assert_eq!(report.tier, "strict");
    let target = fixture.root.path().join("target");
    fs::create_dir(&target).unwrap();
    fs::write(target.join("one.html"), b"ONE").unwrap();
    fs::write(target.join("two.html"), b"TWO").unwrap();
    let verification = verify(&target, &output).unwrap();
    assert_eq!(verification.outcome, VerificationOutcome::Clean);
    let manifest = verification.manifest.unwrap();
    assert_eq!(manifest.files.len(), 2);
    assert!(manifest
        .files
        .iter()
        .any(|file| { file.original_sha256.as_deref() == Some(sha256_hex(b"ONE").as_str()) }));
}

#[test]
fn direct_without_restore_refuses_even_original_bytes_as_drift() {
    let fixture = Fixture::new();
    fixture.inject().unwrap();
    fs::write(fixture.root.path().join("game/one.html"), b"ONE").unwrap();
    fixture.translate("one", "ONE", "Primero");
    fixture.assert_refused_at("one.html");
    assert_eq!(
        fs::read(fixture.root.path().join("game/two.html")).unwrap(),
        b"Dos"
    );
}

#[test]
fn direct_after_partial_restore_still_refuses_drift_on_other_member() {
    let fixture = Fixture::new();
    let partial = fixture
        .manager
        .create_backup(&fixture.root.path().join("game/one.html"))
        .unwrap();
    fixture.inject().unwrap();
    fixture.manager.restore(&partial.id).unwrap();
    fs::write(fixture.root.path().join("game/two.html"), b"drift").unwrap();
    fixture.translate("one", "ONE", "Primero");
    fixture.assert_refused_at("two.html");
    assert_eq!(
        fs::read(fixture.root.path().join("game/one.html")).unwrap(),
        b"ONE"
    );
}

#[test]
fn direct_after_restore_refuses_new_drift_on_restored_member() {
    let fixture = Fixture::new();
    let first = fixture.inject().unwrap();
    fixture.manager.restore(&first.backup_id).unwrap();
    fs::write(fixture.root.path().join("game/one.html"), b"drift").unwrap();
    fixture.assert_refused_at("one.html");
}

#[test]
fn direct_works_after_restoring_the_backup_before_two_injections() {
    let fixture = Fixture::new();
    let first = fixture.inject().unwrap();
    let game = fixture.root.path().join("game/one.html");
    // This writer matches the current text, so the second row names it.
    fixture.translate("one", "Uno", "Primero");
    fixture.inject().unwrap();
    assert_eq!(fs::read(&game).unwrap(), b"Primero");

    fixture.manager.restore(&first.backup_id).unwrap();
    assert_eq!(fs::read(&game).unwrap(), b"ONE");
    fixture.translate("one", "ONE", "Una");

    fs::write(&game, b"drift").unwrap();
    fixture.assert_refused_at("one.html");
    fs::write(&game, b"ONE").unwrap();

    let third = fixture.inject().expect("the game is the original again");
    assert_eq!(third.files_modified, 2);
    assert_eq!(third.pristine_backup_id.as_ref(), Some(&third.backup_id));
    assert_eq!(fs::read(&game).unwrap(), b"Una");
}

#[test]
fn direct_works_after_undoing_only_the_last_injection() {
    for next in ["Primera", "Uno"] {
        let fixture = Fixture::new();
        let first = fixture.inject().unwrap();
        let game = fixture.root.path().join("game/one.html");
        fixture.translate("one", "Uno", "Primero");
        let second = fixture.inject().unwrap();
        fixture.manager.restore(&second.backup_id).unwrap();
        assert_eq!(fs::read(&game).unwrap(), b"Uno");
        fixture.translate("one", "Uno", next);

        fs::write(&game, b"drift").unwrap();
        fixture.assert_refused_at("one.html");
        fs::write(&game, b"Uno").unwrap();

        // Also when the text is the one that the game has already.
        let third = fixture
            .inject()
            .expect("the result of the first injection is Locust's");
        assert_eq!(third.pristine_backup_id.as_ref(), Some(&first.backup_id));
        assert_eq!(fs::read(&game).unwrap(), next.as_bytes());
        let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
        assert_eq!(recording.files.len(), 2);
        for file in &recording.files {
            assert_eq!(
                sha256_file(&recording.root.join(&file.rel)).unwrap(),
                (file.hash.clone(), file.size)
            );
        }
    }
}

#[test]
fn direct_works_after_undoing_once_and_then_again() {
    for to_the_start in [false, true] {
        let fixture = Fixture::new();
        let game = fixture.root.path().join("game/one.html");
        let first = fixture.inject().unwrap();
        fixture.translate("one", "Uno", "Primero");
        let second = fixture.inject().unwrap();
        fixture.manager.restore(&second.backup_id).unwrap();
        fixture.translate("one", "Uno", "Primera");
        let third = fixture.inject().unwrap();

        let (undone, left) = if to_the_start {
            (first, "ONE")
        } else {
            (third, "Uno")
        };
        fixture.manager.restore(&undone.backup_id).unwrap();
        assert_eq!(fs::read(&game).unwrap(), left.as_bytes());
        fixture.translate("one", left, "Otra");
        fixture
            .inject()
            .expect("every state is one that Locust knows");
        assert_eq!(fs::read(&game).unwrap(), b"Otra");
    }
}

#[test]
fn direct_partial_restore_omits_reverted_files_from_recording_union() {
    let fixture = Fixture::new();
    let partial = fixture
        .manager
        .create_backup(&fixture.root.path().join("game/one.html"))
        .unwrap();
    let first = fixture.inject().unwrap();
    fixture.manager.restore(&partial.id).unwrap();
    fixture.db.clear_entries().unwrap();
    fs::write(fixture.root.path().join("game/three.html"), b"THREE").unwrap();
    fixture.translate("three", "THREE", "Tres");
    fixture
        .inject()
        .expect("partial restore must retain only still-applied members");
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    let mut rels: Vec<_> = recording
        .files
        .iter()
        .map(|file| file.rel.as_str())
        .collect();
    rels.sort();
    assert_eq!(rels, vec!["three.html", "two.html"]);
    assert_eq!(recording.pristine_backup.unwrap().id, first.backup_id);
    assert_eq!(
        fs::read(fixture.root.path().join("game/one.html")).unwrap(),
        b"ONE"
    );
}
