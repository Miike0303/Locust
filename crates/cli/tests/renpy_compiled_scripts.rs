//! Ren'Py keeps a compiled `.rpyc` next to each script and compiles a changed
//! script again by itself, so an injection leaves those files alone.
use std::fs;
use std::path::Path;

mod common;
use common::locust;

fn run(root: &Path, args: &[&str]) -> assert_cmd::assert::Assert {
    let mut command = locust();
    command
        .env("LOCUST_DATA_DIR", root.join("profile"))
        .env("LOCUST_BACKUP_ROOT", root.join("backups"))
        .current_dir(root)
        .args(args)
        .assert()
        .success()
}

fn translated_game(root: &Path) {
    fs::create_dir_all(root.join("Game/game")).unwrap();
    fs::write(
        root.join("Game/game/script.rpy"),
        "label start:\n    e \"Hello there!\"\n    e \"See you soon.\"\n",
    )
    .unwrap();
    fs::write(root.join("Game/game/script.rpyc"), "compiled script").unwrap();
    run(root, &["extract", "Game", "-o", "game.db"]);
    run(
        root,
        &["translate", "game.db", "-p", "mock", "-s", "en", "-t", "es"],
    );
}

#[test]
fn direct_works_in_a_game_with_compiled_scripts() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("Game/game");
    translated_game(dir.path());
    let original = fs::read(game.join("script.rpy")).unwrap();
    run(
        dir.path(),
        &["inject", "Game", "-P", "game.db", "-l", "es", "--direct"],
    );
    assert_ne!(fs::read(game.join("script.rpy")).unwrap(), original);
    assert_eq!(
        fs::read(game.join("script.rpyc")).unwrap(),
        b"compiled script"
    );
}

#[test]
fn add_works_again_after_the_game_was_played() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("Game/game");
    translated_game(dir.path());
    // The picker of an old version, with the name it had then.
    fs::write(game.join("locust_language.rpy"), "screen locust_old():\n").unwrap();
    let add = ["inject", "Game", "-P", "game.db", "-l", "es", "-m", "add"];
    run(dir.path(), &add);
    let compiled = [
        "locust_languages.rpyc",
        "locust_language.rpyc",
        "tl/es/script.rpyc",
    ];
    for name in compiled {
        fs::write(game.join(name), "compiled by the game").unwrap();
    }
    run(dir.path(), &add);
    for name in compiled {
        assert_eq!(
            fs::read(game.join(name)).unwrap(),
            b"compiled by the game",
            "{name}"
        );
    }
    let old = fs::read_to_string(game.join("locust_language.rpy")).unwrap();
    assert!(old.lines().all(|line| line.starts_with('#')), "{old}");
}
