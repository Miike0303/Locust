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

/// Runs in a folder that holds the game `Game`, and returns what the command printed.
fn run(dir: &std::path::Path, folder: &str, args: &[&str]) -> (bool, String) {
    let output = locust()
        .env("LOCUST_DATA_DIR", dir.join("profile"))
        .env("LOCUST_BACKUP_ROOT", dir.join("backups"))
        .current_dir(dir.join(folder))
        .args(args)
        .output()
        .unwrap();
    let text = [output.stdout, output.stderr].concat();
    (
        output.status.success(),
        String::from_utf8_lossy(&text).into_owned(),
    )
}

fn renpy_game() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("Game/game");
    std::fs::create_dir_all(&game).unwrap();
    std::fs::write(
        game.join("script.rpy"),
        "label start:\n    e \"Hello there!\"\n",
    )
    .unwrap();
    dir
}

#[test]
fn translate_fails_when_the_scope_names_nothing_in_the_project() {
    let (dir, project) = project();
    let ids = dir.path().join("ids.txt");
    std::fs::write(&ids, "rwo\n").unwrap();
    let ids = ids.to_str().unwrap().to_owned();
    let translate = |scope: &[&str]| {
        let output = locust()
            .arg("translate")
            .arg(&project)
            .args(["-p", "mock", "-s", "en", "-t", "es"])
            .args(scope)
            .output()
            .unwrap();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        (output.status.success(), stderr)
    };
    for (scope, wrong) in [
        (&["--file", "scrip.rpy"][..], "scrip.rpy"),
        (
            &["--file", "script.rpy", "--file", "typo.rpy"][..],
            "typo.rpy",
        ),
        (&["--ids-from", &ids][..], "rwo"),
    ] {
        let (success, stderr) = translate(scope);
        assert!(!success, "{scope:?}: {stderr}");
        assert!(stderr.contains(wrong), "{scope:?}: {stderr}");
    }
    let db = Database::open(&project).unwrap();
    assert!(db.get_entry("row").unwrap().unwrap().translation.is_none());
    drop(db);

    // A file with nothing left to translate is not a mistake.
    for _ in 0..2 {
        let (success, stderr) = translate(&["--file", "script.rpy"]);
        assert!(success, "{stderr}");
    }
}

#[test]
fn glossary_add_needs_a_language_pair_that_can_match() {
    let (_dir, project) = project();
    let add = |term: &str, pair: &str| {
        locust()
            .args(["glossary", "add"])
            .arg(&project)
            .args(["-t", term, "-T", "Gremio", "-l", pair])
            .output()
            .unwrap()
    };
    for (term, pair) in [
        ("Guild", "es"),
        ("Guild", "en_es"),
        ("Guild", "-es"),
        ("Guild", "en-"),
        (" ", "en-es"),
    ] {
        let output = add(term, pair);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(!output.status.success(), "{term:?} {pair}: {stderr}");
        assert!(!stderr.contains("panicked"), "{stderr}");
    }
    let stderr = add("Guild", "es").stderr;
    assert!(String::from_utf8_lossy(&stderr).contains("en-es"));
    for pair in ["en-es", "auto-es", "zh-Hant-pt-BR"] {
        assert!(add("Guild", pair).status.success(), "{pair}");
    }
}

#[test]
fn add_mode_refuses_an_output_folder_it_would_not_use() {
    let dir = renpy_game();
    let (success, text) = run(dir.path(), "", &["extract", "Game", "-o", "game.db"]);
    assert!(success, "{text}");
    let inject = |args: &[&str]| {
        let base = ["inject", "Game", "-P", "game.db", "-l", "es"];
        run(dir.path(), "", &[&base[..], args].concat())
    };
    let (success, text) = inject(&["-m", "add", "-o", "out"]);
    assert!(!success, "{text}");
    assert!(text.contains("--output-dir"), "{text}");
    assert!(!dir.path().join("Game/game/tl").exists());
    assert!(!dir.path().join("backups").exists());

    let (success, text) = inject(&[]);
    assert!(!success, "{text}");
    assert!(text.contains("-o <output_dir>"), "{text}");
    assert!(text.contains("--direct"), "{text}");
}

#[test]
fn the_current_folder_is_a_game_like_any_other() {
    let dir = renpy_game();
    let (success, text) = run(dir.path(), "Game", &["extract", "."]);
    assert!(success, "{text}");
    let project = dir.path().join("Game/Game.locust.db");
    assert!(project.is_file(), "{text}");
    std::fs::rename(&project, dir.path().join("game.db")).unwrap();
    let db = Database::open(&dir.path().join("game.db")).unwrap();
    let mut rows = db.get_entries(&Default::default()).unwrap();
    for row in &mut rows {
        row.translation = Some("¡Hola!".into());
        row.status = locust_core::models::StringStatus::Translated;
    }
    db.save_entries(&rows).unwrap();
    drop(db);
    let inject = [
        "inject",
        ".",
        "-P",
        "../game.db",
        "-l",
        "es",
        "-o",
        "../out",
    ];
    let (success, text) = run(dir.path(), "Game", &inject);
    assert!(success, "{text}");
    assert!(dir.path().join("out/Game-es").is_dir(), "{text}");
}

#[test]
fn a_config_file_that_is_not_there_is_named() {
    let output = locust()
        .args(["--config", "typo.json", "providers"])
        .output()
        .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("typo.json"), "{stderr}");
    let output = locust().arg("providers").output().unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(!stderr.contains("warning"), "{stderr}");
}

/// The default label is the Spanish one.
#[test]
fn register_lang_does_not_call_another_language_spanish() {
    let dir = renpy_game();
    let register = |args: &[&str]| {
        run(
            dir.path(),
            "",
            &[&["register-lang", "Game"][..], args].concat(),
        )
    };
    let (success, text) = register(&["-l", "fr"]);
    assert!(!success, "{text}");
    assert!(text.contains("--label"), "{text}");
    for args in [&["-l", "es-MX"][..], &["-l", "fr", "--label", "Français"]] {
        let (_, text) = register(args);
        assert!(!text.contains("--label"), "{text}");
    }
}
