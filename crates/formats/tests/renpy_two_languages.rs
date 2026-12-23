//! Every language that Locust adds to a Ren'Py game rewrites the same list of
//! languages, and each language has its own project.
use std::path::{Path, PathBuf};
use std::sync::Arc;

use locust_core::backup::BackupManager;
use locust_core::database::Database;
use locust_core::extraction::{FormatPlugin, FormatRegistry, MultiLangInjector, MultiLangReport};
use locust_core::injection_transaction::{has_original_backup, write_files_and_record_under_lock};
use locust_core::models::OutputMode;
use locust_core::patch::GameLock;
use locust_formats::renpy::RenPyPlugin;

const PICKER: &str = "game/locust_languages.rpy";

struct Project {
    game: PathBuf,
    language: &'static str,
    db: Arc<Database>,
    backups: Arc<BackupManager>,
}

impl Project {
    fn new(root: &Path, language: &'static str) -> Self {
        let game = root.join("Game");
        let db = Arc::new(Database::open_in_memory().unwrap());
        let mut rows = RenPyPlugin::new().extract(&game).unwrap();
        for row in &mut rows {
            row.translation = Some(format!("{language} text"));
        }
        db.save_entries(&rows).unwrap();
        Self {
            game,
            language,
            db,
            backups: Arc::new(BackupManager::new(root.join("backups"))),
        }
    }

    async fn add(&self) -> MultiLangReport {
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(RenPyPlugin::new()));
        let (tx, _rx) = tokio::sync::mpsc::channel(20);
        MultiLangInjector::new(Arc::new(registry), self.db.clone(), self.backups.clone())
            .inject(
                &self.game,
                "renpy",
                OutputMode::Add,
                vec![self.language.into()],
                None,
                tx,
            )
            .await
            .unwrap()
    }
}

fn game() -> tempfile::TempDir {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(temp.path().join("Game/game")).unwrap();
    std::fs::write(
        temp.path().join("Game/game/script.rpy"),
        "label start:\n    e \"Hello there!\"\n",
    )
    .unwrap();
    temp
}

#[tokio::test]
async fn a_language_can_be_added_again_after_another_one() {
    let temp = game();
    let spanish = Project::new(temp.path(), "es");
    let french = Project::new(temp.path(), "fr");
    for project in [&spanish, &french, &spanish, &french, &spanish] {
        let report = project.add().await;
        assert!(report.languages_failed.is_empty(), "{report:?}");
        let recorded = project.db.get_injection(Some(project.language));
        for file in recorded.unwrap().unwrap().files {
            assert_eq!(
                locust_core::database::sha256_file(&project.game.join(&file.rel)).unwrap(),
                (file.hash, file.size)
            );
        }
    }
    let picker = std::fs::read_to_string(spanish.game.join(PICKER)).unwrap();
    assert!(
        picker.contains("\"es\"") && picker.contains("\"fr\""),
        "{picker}"
    );
}

#[tokio::test]
async fn the_backup_of_a_second_language_is_not_the_original_game() {
    let temp = game();
    let spanish = Project::new(temp.path(), "es");
    let french = Project::new(temp.path(), "fr");
    let is_original = |project: &Project| {
        let recording = project.db.get_injection(Some(project.language));
        has_original_backup(&recording.unwrap().unwrap(), &project.backups)
    };
    for (project, original) in [(&spanish, true), (&french, false), (&spanish, true)] {
        project.add().await;
        assert_eq!(is_original(project), original, "{}", project.language);
    }
    let recording = spanish.db.get_injection(Some("es")).unwrap().unwrap();
    std::fs::remove_dir_all(
        temp.path()
            .join("backups")
            .join(recording.pristine_backup.unwrap().id),
    )
    .unwrap();
    assert!(!is_original(&spanish));
}

#[tokio::test]
async fn a_shared_file_that_somebody_edited_is_still_refused() {
    let temp = game();
    let spanish = Project::new(temp.path(), "es");
    spanish.add().await;
    let report = Project::new(temp.path(), "fr").add().await;
    assert!(report.languages_failed.is_empty(), "{report:?}");
    let picker = spanish.game.join(PICKER);
    std::fs::write(&picker, "# mine\n").unwrap();
    let report = spanish.add().await;
    assert_eq!(report.languages_failed.len(), 1, "{report:?}");
    assert!(report.languages_failed[0].1.contains("source_changed"));
    assert_eq!(std::fs::read(&picker).unwrap(), b"# mine\n");
}

#[tokio::test]
async fn registering_a_language_may_change_a_file_of_another_one() {
    let temp = game();
    let spanish = Project::new(temp.path(), "es");
    spanish.add().await;
    let lock = GameLock::acquire(&spanish.game).unwrap();
    let files = [(PathBuf::from("game/tl/es/script.rpy"), b"# menu\n".to_vec())];
    write_files_and_record_under_lock(&lock, &files, "register-language", |_| Ok(()), || Ok(()))
        .unwrap();
    drop(lock);
    let report = spanish.add().await;
    assert!(report.languages_failed.is_empty(), "{report:?}");
}
