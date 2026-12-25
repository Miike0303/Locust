//! Opening a game again after its translation went to a copy or to files of its own.

use std::{fs, path::PathBuf, sync::Arc};

use locust_core::{
    backup::BackupManager,
    database::Database,
    extraction::{inject_direct, FormatRegistry, MultiLangInjector},
    models::OutputMode,
    project::{open_project, preflight_project_open, ProjectOpenPreflight},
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
async fn a_direct_translation_is_still_checked_when_a_language_was_added_before() {
    let fixture = Fixture::new().await;
    fixture.inject(OutputMode::Add).await;
    inject_direct(
        &fixture.registry,
        &fixture.db,
        &fixture.backups(),
        &fixture.game,
        "renpy",
        &["es".into()],
    )
    .unwrap();
    let preflight = fixture.preflight();
    assert!(
        !matches!(preflight, ProjectOpenPreflight::Extract),
        "{preflight:?}"
    );
}
