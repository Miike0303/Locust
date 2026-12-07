//! Opt-in extraction checks against real games. Each test needs its own
//! variable and fails without it, so run them one at a time, for example:
//! LOCUST_REAL_RENPY=<copy of the game> cargo test -p locust-formats --test real_games test_renpy_rpa_detect_and_extract -- --ignored --nocapture
use std::path::PathBuf;

#[test]
#[ignore = "requires LOCUST_REAL_RPGMAKER_XP pointing to a copy of the game Legend of Queen Opala - Origin"]
fn test_rpgmaker_xp_detect_and_extract() {
    let game_dir = env_path("LOCUST_REAL_RPGMAKER_XP");

    let registry = locust_formats::default_registry();

    let plugin = registry
        .detect(&game_dir)
        .expect("Should detect RPG Maker XP");
    assert_eq!(plugin.id(), "rpgmaker-vxa");
    println!("Detected as: {}", plugin.name());

    // Detect from exe via resolve
    let exe = game_dir.join("Game.exe");
    let resolved = locust_core::extraction::resolve_game_root(&exe, &registry);
    println!("Resolved exe to: {}", resolved.display());
    assert!(registry.detect(&resolved).is_some());

    let entries = plugin.extract(&game_dir).expect("Should extract strings");
    println!("RPG Maker XP: {} strings extracted", entries.len());
    assert!(!entries.is_empty(), "Should have extracted strings");

    for e in entries.iter().take(10) {
        println!("  [{}] {}", e.id, preview(&e.source, 80));
    }
}

#[test]
#[ignore = "requires LOCUST_REAL_SUGARCUBE pointing to a copy of the game The SUP"]
fn test_sugarcube_html_detect_and_extract() {
    let game_dir = env_path("LOCUST_REAL_SUGARCUBE");

    let registry = locust_formats::default_registry();

    let plugin = registry.detect(&game_dir).expect("Should detect SugarCube");
    assert_eq!(plugin.id(), "sugarcube");
    println!("Detected as: {}", plugin.name());

    let html_file = game_dir.join("The SUP.html");
    let resolved = locust_core::extraction::resolve_game_root(&html_file, &registry);
    println!("Resolved html to: {}", resolved.display());
    assert!(registry.detect(&resolved).is_some());

    let entries = plugin.extract(&game_dir).expect("Should extract strings");
    println!("SugarCube: {} strings extracted", entries.len());
    assert!(!entries.is_empty(), "Should have extracted strings");

    for e in entries.iter().take(10) {
        let text = preview(&e.source, 80);
        println!("  [{}] {}", preview(&e.id, 50), text);
    }
}

#[test]
#[ignore = "requires LOCUST_REAL_RENPY pointing to a copy of the game FindingCloud9"]
fn test_renpy_rpa_detect_and_extract() {
    let game_dir = env_path("LOCUST_REAL_RENPY");

    let registry = locust_formats::default_registry();

    let plugin = registry.detect(&game_dir).expect("Should detect Ren'Py");
    assert_eq!(plugin.id(), "renpy");
    println!("Detected as: {}", plugin.name());

    let exe = game_dir.join("FindingCloud9.exe");
    let resolved = locust_core::extraction::resolve_game_root(&exe, &registry);
    println!("Resolved exe to: {}", resolved.display());
    assert!(registry.detect(&resolved).is_some());

    let entries = plugin.extract(&game_dir).expect("Should extract strings");
    println!("Ren'Py: {} strings extracted", entries.len());
    assert!(
        !entries.is_empty(),
        "Should have extracted strings from RPA"
    );

    for e in entries.iter().take(10) {
        let text = preview(&e.source, 80);
        println!("  [{}] {}", preview(&e.id, 50), text);
    }
}

/// The game directory named by the environment variable `name`. These tests
/// run only when asked for, so a missing variable or folder fails instead of
/// passing without testing anything.
fn env_path(name: &str) -> PathBuf {
    let path = PathBuf::from(std::env::var_os(name).unwrap_or_else(|| {
        panic!("Set {name} to a copy of the game before running this ignored test")
    }));
    assert!(
        path.is_dir(),
        "{name} is not a directory: {}",
        path.display()
    );
    path
}

/// The first `max` characters of `text`. Slicing by bytes would panic inside
/// a multi-byte character such as a curly quote or an ellipsis.
fn preview(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
