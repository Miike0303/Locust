use std::path::Path;
use std::sync::Arc;

use serde_json::json;

use super::{Database, TranslationRun};
use crate::models::StringEntry;

const CHAIN: [&str; 2] = ["paid", "other"];

fn project(dir: &Path) -> Arc<Database> {
    let db = Database::open(&dir.join("game.locust.db")).unwrap();
    let rows: Vec<_> = ["a", "b", "c"]
        .iter()
        .map(|id| StringEntry::new(*id, "Hello", dir.join("a.txt")))
        .collect();
    db.save_entries(&rows).unwrap();
    Arc::new(db)
}

fn chain() -> Vec<String> {
    CHAIN.map(String::from).to_vec()
}

#[test]
fn one_run_at_a_time_translates_a_project() {
    let dir = tempfile::tempdir().unwrap();
    let ours = project(dir.path());
    let theirs = Arc::new(Database::open(&ours.path()).unwrap());
    let run = ours.begin_run(&chain(), "en", "es", true).unwrap();
    let refused = theirs.begin_run(&chain(), "en", "es", true).err().unwrap();
    assert!(refused
        .to_string()
        .contains("already translating this project"));
    // Opening the project there leaves the running one alone.
    theirs.settle_interrupted_run().unwrap();
    assert!(theirs.get_translation_runs().unwrap().is_empty());
    run.finish();
    theirs
        .begin_run(&chain(), "en", "es", true)
        .unwrap()
        .finish();
    assert!(ours.get_translation_runs().unwrap().is_empty());
}

#[tokio::test]
async fn a_run_that_was_cut_leaves_its_lines_and_an_unknown_cost() {
    let dir = tempfile::tempdir().unwrap();
    let db = project(dir.path());
    db.save_translation("a", "Antes", "paid").await.unwrap();
    // Dropped without `finish`, as when the process ends.
    drop(db.begin_run(&chain(), "en", "es", true).unwrap());
    db.save_translation("b", "Hola", "other").await.unwrap();
    assert!(!db.get_stats().unwrap().cost_is_incomplete);

    db.settle_interrupted_run().unwrap();
    let runs = db.get_translation_runs().unwrap();
    assert_eq!(runs.len(), 1);
    assert_eq!(runs[0].provider, "other");
    assert_eq!(runs[0].strings_translated, 1);
    assert_eq!(
        (runs[0].source_lang.as_str(), runs[0].target_lang.as_str()),
        ("en", "es")
    );
    assert!(!runs[0].cost_is_complete);
    assert!(db.get_stats().unwrap().cost_is_incomplete);

    // Once only.
    db.settle_interrupted_run().unwrap();
    db.begin_run(&chain(), "en", "es", true).unwrap().finish();
    assert_eq!(db.get_translation_runs().unwrap().len(), 1);
}

#[tokio::test]
async fn a_provider_that_ended_before_the_cut_is_not_counted_again() {
    let dir = tempfile::tempdir().unwrap();
    let db = project(dir.path());
    drop(db.begin_run(&chain(), "en", "es", true).unwrap());
    let run = |provider: &str| TranslationRun {
        id: 0,
        started_at: chrono::Utc::now().to_rfc3339(),
        duration_secs: 1.0,
        provider: provider.into(),
        source_lang: "en".into(),
        target_lang: "es".into(),
        // Most of them from memory.
        strings_translated: 60,
        tokens_used: 0,
        input_tokens: 0,
        output_tokens: 0,
        cost_usd: 0.5,
        cost_is_complete: true,
    };
    db.save_translation("a", "Hola", "paid").await.unwrap();
    db.record_translation_run(&run("paid")).await.unwrap();
    db.save_translation("b", "Hola", "other").await.unwrap();
    db.settle_interrupted_run().unwrap();
    let runs = db.get_translation_runs().unwrap();
    let cut: Vec<_> = runs.iter().filter(|run| !run.cost_is_complete).collect();
    assert_eq!(cut.len(), 1);
    assert_eq!(
        (cut[0].provider.as_str(), cut[0].strings_translated),
        ("other", 1)
    );

    // The process ended after the last record: nothing is unknown.
    drop(db.begin_run(&chain()[..1], "en", "es", true).unwrap());
    db.record_translation_run(&run("paid")).await.unwrap();
    db.settle_interrupted_run().unwrap();
    assert_eq!(db.get_translation_runs().unwrap().len(), 3);
}

#[test]
fn a_free_run_that_was_cut_is_not_an_unknown_cost() {
    let dir = tempfile::tempdir().unwrap();
    let db = project(dir.path());
    drop(db.begin_run(&chain(), "en", "es", false).unwrap());
    db.settle_interrupted_run().unwrap();
    assert!(db.get_translation_runs().unwrap().is_empty());
}

#[tokio::test]
async fn a_pivot_project_does_not_take_the_open_run() {
    let dir = tempfile::tempdir().unwrap();
    let db = project(dir.path());
    db.set_project_metadata("source_lang", &json!("ja"))
        .unwrap();
    for id in ["a", "b", "c"] {
        db.save_translation(id, "Hola", "paid").await.unwrap();
    }
    drop(db.begin_run(&chain(), "ja", "en", true).unwrap());
    let output = dir.path().join("pivot.locust.db");
    db.pivot_to(&output).unwrap();
    let pivot = Database::open(&output).unwrap();
    pivot.settle_interrupted_run().unwrap();
    assert!(pivot.get_translation_runs().unwrap().is_empty());
}
