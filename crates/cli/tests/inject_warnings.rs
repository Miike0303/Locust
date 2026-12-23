use std::fs;

mod common;
use common::locust;

#[test]
fn inject_prints_what_the_format_warns_about() {
    let dir = tempfile::tempdir().unwrap();
    let game = dir.path().join("Game/game");
    fs::create_dir_all(game.join("tl/pt-BR")).unwrap();
    fs::write(
        game.join("script.rpy"),
        "label start:\n    e \"Hello there!\"\n",
    )
    .unwrap();
    fs::write(
        game.join("tl/pt-BR/script.rpy"),
        "translate pt-BR strings:\n",
    )
    .unwrap();
    let run = |args: &[&str]| {
        let mut command = locust();
        let output = command
            .env("LOCUST_DATA_DIR", dir.path().join("profile"))
            .env("LOCUST_BACKUP_ROOT", dir.path().join("backups"))
            .current_dir(dir.path())
            .args(args)
            .assert()
            .success();
        String::from_utf8(output.get_output().stdout.clone()).unwrap()
    };
    run(&["extract", "Game", "-o", "game.db"]);
    run(&["translate", "game.db", "-p", "mock", "-s", "en", "-t", "es"]);
    let shown = run(&["inject", "Game", "-P", "game.db", "-l", "es", "-m", "add"]);
    let warnings: Vec<&str> = shown
        .lines()
        .filter(|line| line.trim_start().starts_with("warning:"))
        .collect();
    assert_eq!(warnings.len(), 1, "{shown}");
    assert!(warnings[0].contains("game/tl/pt-BR"), "{shown}");
}
