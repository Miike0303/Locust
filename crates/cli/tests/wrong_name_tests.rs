//! A name that matches nothing must fail, so a script does not read it as done.

use locust_core::database::Database;
use locust_core::models::StringEntry;

mod common;
use common::locust;

fn project() -> (tempfile::TempDir, std::path::PathBuf) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("project.db");
    let db = Database::open(&path).unwrap();
    db.save_entries(&[StringEntry::new("row", "Hello world", "script.rpy".into())])
        .unwrap();
    drop(db);
    (dir, path)
}

fn translate(args: &[&str]) -> std::process::Output {
    let (_dir, project) = project();
    locust()
        .arg("translate")
        .arg(&project)
        .args(["-s", "en", "-t", "es"])
        .args(args)
        .output()
        .unwrap()
}

#[test]
fn translate_fails_when_no_requested_provider_exists() {
    for args in [
        &["-p", "gogle"][..],
        &["-p", "gogle", "--fallback", "depl"][..],
    ] {
        let output = translate(args);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{args:?}: {stderr}");
        assert!(stderr.contains("'gogle'"), "{args:?}: {stderr}");
        assert!(stderr.contains("locust providers"), "{args:?}: {stderr}");
    }
}

#[test]
fn translate_still_uses_a_fallback_when_the_first_provider_is_missing() {
    let output = translate(&["-p", "gogle", "--fallback", "mock"]);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "{stderr}");
    assert!(
        stderr.contains("provider 'gogle' not found, will skip"),
        "{stderr}"
    );
}

#[test]
fn glossary_delete_fails_when_the_term_is_not_there() {
    let (_dir, project) = project();
    let glossary = |args: &[&str]| {
        locust()
            .args(["glossary", args[0]])
            .arg(&project)
            .args(&args[1..])
            .args(["--lang-pair", "en-es"])
            .output()
            .unwrap()
    };
    let added = glossary(&["add", "--term", "Potion", "--translation", "Poción"]);
    assert!(added.status.success());

    let missing = glossary(&["delete", "--term", "potion"]);
    let stderr = String::from_utf8_lossy(&missing.stderr);
    assert!(!missing.status.success(), "{stderr}");
    assert!(stderr.contains("potion"), "{stderr}");
    assert!(!String::from_utf8_lossy(&missing.stdout).contains("Deleted"));

    assert!(glossary(&["delete", "--term", "Potion"]).status.success());
    let db = Database::open(&project).unwrap();
    assert!(db.get_glossary("en-es").unwrap().is_empty());
}
