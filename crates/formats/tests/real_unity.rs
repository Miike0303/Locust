//! Opt-in extraction check against a real Unity game.
//! Run with: LOCUST_REAL_UNITY=<copy of the game> cargo test -p locust-formats --test real_unity -- --ignored --nocapture
use locust_core::extraction::FormatPlugin;
use std::path::PathBuf;

#[test]
#[ignore = "requires LOCUST_REAL_UNITY pointing to a copy of the game Out of Touch"]
fn test_unity_oot_extract() {
    let game_dir = PathBuf::from(std::env::var_os("LOCUST_REAL_UNITY").unwrap_or_else(|| {
        panic!("Set LOCUST_REAL_UNITY to a copy of the game before running this ignored test")
    }));
    assert!(
        game_dir.is_dir(),
        "LOCUST_REAL_UNITY is not a directory: {}",
        game_dir.display()
    );

    let plugin = locust_formats::unity::UnityPlugin::new();
    assert!(plugin.detect(&game_dir), "Should detect Unity");

    let entries = plugin.extract(&game_dir).unwrap();
    println!("Extracted {} entries", entries.len());

    let dialogue = entries
        .iter()
        .filter(|e| e.tags.contains(&"dialogue".to_string()))
        .count();
    let menu = entries
        .iter()
        .filter(|e| e.tags.contains(&"menu".to_string()))
        .count();
    println!("  Dialogue: {}, Menu: {}", dialogue, menu);

    for e in entries.iter().take(15) {
        let ctx = e.context.as_deref().unwrap_or("-");
        println!(
            "  [{}] ({}) {}",
            preview(&e.id, 30),
            ctx,
            preview(&e.source, 60)
        );
    }

    assert!(
        entries.len() > 1000,
        "Should have lots of dialogue, got {}",
        entries.len()
    );
}

/// The first `max` characters of `text`. Slicing by bytes would panic inside
/// a multi-byte character such as a curly quote or an ellipsis.
fn preview(text: &str, max: usize) -> String {
    text.chars().take(max).collect()
}
