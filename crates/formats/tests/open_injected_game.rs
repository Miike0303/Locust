//! Opening a game again after its translation went to a copy or to files of its own.

use std::{fs, path::PathBuf, sync::Arc};

use locust_core::{
    backup::{BackupEntry, BackupManager},
    database::{Database, RecordedBackup},
    extraction::{inject_direct, FormatRegistry, MultiLangInjector, MultiLangReport},
    injection_transaction::write_files_and_record_under_lock,
    models::{OutputMode, StringStatus},
    patch::{apply, pack_with_pristine_backup, rollback, ApplyOptions, GameLock, PackOptions},
    project::{
        open_project, preflight_project_open, update_project, GameUpdate, ProjectOpenPreflight,
    },
};
use locust_formats::{kirikiri::KirikiriPlugin, kirikiri_xp3::write_xp3, renpy::RenPyPlugin};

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
        let report = self.try_inject(mode, "es").await;
        assert!(report.languages_failed.is_empty(), "{report:?}");
    }

    async fn try_inject(&self, mode: OutputMode, language: &str) -> MultiLangReport {
        let injector = MultiLangInjector::new(
            self.registry.clone(),
            self.db.clone(),
            Arc::new(self.backups()),
        );
        let output = (mode == OutputMode::Replace).then(|| self.temp.path().join("out"));
        let (progress, _events) = tokio::sync::mpsc::channel(64);
        let languages = vec![language.into()];
        injector
            .inject(&self.game, "renpy", mode, languages, output, progress)
            .await
            .unwrap()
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

    fn pack(&self) -> PathBuf {
        let output = self.temp.path().join("es.zip");
        let options = PackOptions {
            game_path: self.game.clone(),
            lang: Some("es".into()),
            output: output.clone(),
            pristine: None,
            engine: Some("renpy".into()),
            project: self.db.path(),
            require_pristine: false,
            game: None,
        };
        pack_with_pristine_backup(&self.db, options, &self.backups(), None, true).unwrap();
        output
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

/// It has the texts next to those of the game.
#[tokio::test]
async fn a_patch_that_only_adds_a_language_opens_without_a_warning() {
    let author = Fixture::new().await;
    author.inject(OutputMode::Add).await;
    let patch = author.pack();
    let fixture = Fixture::new().await;
    let options = ApplyOptions {
        confirm_legacy: true,
        ..Default::default()
    };
    apply(&fixture.game, &patch, options, |_| {}).unwrap();
    assert!(fixture.game.join("game/tl/es/script.rpy").is_file());
    fixture.assert_opens("with the added language");
}

/// A player's patch, made in another project, is in the folder of the translator.
#[tokio::test]
async fn a_game_with_a_patch_installed_asks_before_its_text_becomes_the_source() {
    let author = Fixture::new().await;
    author.translate("Amanece.").await;
    author.direct();
    let patch = author.pack();

    let fixture = Fixture::new().await;
    fixture.assert_opens("before the patch");
    apply(&fixture.game, &patch, Default::default(), |_| {}).unwrap();
    let ProjectOpenPreflight::NeedsAttention { reason } = fixture.preflight() else {
        panic!("the patch is not seen");
    };
    assert!(reason.contains("patch is installed"), "{reason}");
    assert!(reason.contains("script.rpy"), "{reason}");
    let update = GameUpdate {
        database_path: &fixture.db.path(),
        old_game: &fixture.game,
        new_game: &fixture.game,
        format_id: "renpy",
    };
    let live = Database::open_in_memory().unwrap();
    let error = update_project(&live, &fixture.registry, &update).unwrap_err();
    assert!(error.to_string().contains("patch is installed"), "{error}");

    // The files of a new version over it are not the ones of the patch.
    let script = fixture.game.join("game/script.rpy");
    let patched = fs::read(&script).unwrap();
    fs::write(&script, "label start:\n    \"It is noon.\"\n").unwrap();
    fixture.assert_opens("with the new version");
    fs::write(&script, patched).unwrap();
    rollback(&fixture.game, Default::default()).unwrap();
    fixture.assert_opens("after undoing the patch");
}

#[tokio::test]
async fn a_direct_injection_works_after_undoing_an_added_language() {
    let fixture = Fixture::new().await;
    fixture.inject(OutputMode::Add).await;
    let backup = fixture.backups().list_backups().unwrap().remove(0).id;
    fixture.backups().restore(&backup).unwrap();
    fixture.assert_opens("after undoing the language");
    fixture.direct();
    let script = fs::read_to_string(fixture.game.join("game/script.rpy")).unwrap();
    assert!(script.contains("Es de mañana."), "{script}");
    let recording = fixture.db.get_injection(Some("es")).unwrap().unwrap();
    assert_eq!(recording.files.len(), 1, "{:?}", recording.files);
}

/// The lines of the added language are found by the original text.
#[tokio::test]
async fn a_language_is_not_added_to_a_game_with_a_direct_translation() {
    let fixture = Fixture::new().await;
    let direct = fixture.direct();
    let script = fs::read(fixture.game.join("game/script.rpy")).unwrap();
    let report = fixture.try_inject(OutputMode::Add, "fr").await;
    let (language, reason) = &report.languages_failed[0];
    assert_eq!(language, "fr");
    assert!(
        reason.contains("Add refused") && reason.contains("game/script.rpy"),
        "{reason}"
    );
    assert!(!fixture.game.join("game/tl").exists());
    assert_eq!(
        fs::read(fixture.game.join("game/script.rpy")).unwrap(),
        script
    );
    assert_eq!(fixture.backups().list_backups().unwrap().len(), 1);

    fixture.backups().restore(&direct).unwrap();
    let report = fixture.try_inject(OutputMode::Add, "fr").await;
    assert!(report.languages_failed.is_empty(), "{report:?}");
    assert!(fixture.game.join("game/tl/fr").is_dir());
}

/// The translated script no longer has the lines that the added language names.
#[tokio::test]
async fn a_direct_translation_says_which_added_languages_it_hides() {
    for (language, hides) in [("fr", true), ("es", false)] {
        let fixture = Fixture::new().await;
        fixture.inject(OutputMode::Add).await;
        let (registry, db, game) = (&fixture.registry, &fixture.db, &fixture.game);
        let languages = [language.to_string()];
        let report =
            inject_direct(registry, db, &fixture.backups(), game, "renpy", &languages).unwrap();
        let mut warnings = report.warnings.iter();
        assert_eq!(
            warnings.any(|text| text.contains("added to it (es)")),
            hides,
            "{report:?}"
        );
    }
}

/// The archive of the patch goes before the one of the game.
#[tokio::test]
async fn a_patch_with_an_archive_of_its_own_asks_too() {
    let folder = tempfile::tempdir().unwrap();
    let archive = |text: &str| {
        let script = format!("*start\r\n{text}[p]\r\n").into_bytes();
        write_xp3(&[("scenario/first.ks".into(), script)]).unwrap()
    };
    let mut registry = FormatRegistry::new();
    registry.register(Box::new(KirikiriPlugin::new()));
    let registry = Arc::new(registry);
    let backups = BackupManager::new(folder.path().join("backups"));
    let project = |name: &str| {
        let game = folder.path().join(name);
        fs::create_dir(&game).unwrap();
        fs::write(game.join("data.xp3"), archive("It is morning.")).unwrap();
        let db = Database::open_in_memory().unwrap();
        open_project(&db, &registry, &game, None).unwrap();
        let mut rows = db.get_entries(&Default::default()).unwrap();
        assert_eq!(rows.len(), 1);
        rows[0].translation = Some("Amanece.[p]".into());
        rows[0].status = StringStatus::Approved;
        db.save_entries(&rows).unwrap();
        (game, db)
    };
    let (author, author_db) = project("author");
    let languages = ["es".into()];
    inject_direct(
        &registry, &author_db, &backups, &author, "kirikiri", &languages,
    )
    .unwrap();
    assert!(author.join("patch.xp3").is_file());
    let patch = folder.path().join("es.zip");
    let options = PackOptions {
        game_path: author,
        lang: Some("es".into()),
        output: patch.clone(),
        pristine: None,
        engine: Some("kirikiri".into()),
        project: author_db.path(),
        require_pristine: false,
        game: None,
    };
    pack_with_pristine_backup(&author_db, options, &backups, None, true).unwrap();

    let (game, _db) = project("game");
    let options = ApplyOptions {
        confirm_legacy: true,
        ..Default::default()
    };
    apply(&game, &patch, options, |_| {}).unwrap();
    let preflight = preflight_project_open(&registry, &game, None).unwrap();
    let ProjectOpenPreflight::NeedsAttention { reason } = preflight else {
        panic!("the patch is not seen: {preflight:?}");
    };
    assert!(reason.contains("patch.xp3"), "{reason}");
}
