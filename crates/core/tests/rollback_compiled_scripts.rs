//! Ren'Py compiles each script to a `.rpyc` and loads it when the script is gone.
use locust_core::database::sha256_hex;
use locust_core::patch::{apply, preview_rollback, rollback, ApplyOptions, RollbackOptions};
use md5::{Digest, Md5};

/// Writes a patch with (path, new content, content that it replaces).
fn write_patch(zip: &std::path::Path, files: &[(&str, &[u8], Option<&str>)]) {
    let entries: Vec<_> = files
        .iter()
        .map(|(path, bytes, original)| {
            serde_json::json!({
                "path": path, "size": bytes.len(), "added": original.is_none(),
                "patched_sha256": sha256_hex(bytes),
                "original_sha256": original.map(|text| sha256_hex(text.as_bytes())),
            })
        })
        .collect();
    let manifest = serde_json::json!({
        "schema_version": 1, "patch_id": "compiled", "game_name": "game", "engine": "renpy",
        "language": "es", "patch_version": "1.0.0", "generator_version": "test",
        "created_at": "2026-12-22T00:00:00Z", "files": entries,
    });
    let mut writer = zip::ZipWriter::new(std::fs::File::create(zip).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    let manifest = manifest.to_string();
    let payload = files.iter().map(|(path, bytes, _)| (*path, *bytes));
    for (path, bytes) in payload.chain([("locust-patch.json", manifest.as_bytes())]) {
        use std::io::Write;
        writer.start_file(path, options).unwrap();
        writer.write_all(bytes).unwrap();
    }
    writer.finish().unwrap();
}

/// A patch can carry compiled scripts too. The undo puts the game's own back.
#[test]
fn undoing_a_patch_keeps_the_compiled_script_that_it_replaced() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    std::fs::create_dir_all(game.join("game")).unwrap();
    let compiled = game.join("game/locust_languages.rpyc");
    std::fs::write(&compiled, "of the game").unwrap();
    let zip = temp.path().join("patch.zip");
    // It ends like the ones that Ren'Py makes from this script.
    let replacement = Md5::digest("picker");
    write_patch(
        &zip,
        &[
            ("game/locust_languages.rpy", b"picker", None),
            (
                "game/locust_languages.rpyc",
                &replacement,
                Some("of the game"),
            ),
        ],
    );
    apply(&game, &zip, ApplyOptions::default(), |_| {}).unwrap();
    rollback(&game, RollbackOptions::default()).unwrap();
    assert_eq!(std::fs::read(&compiled).unwrap(), b"of the game");
}

#[test]
fn undoing_a_forced_patch_names_the_compiled_script_of_a_file_that_was_missing() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    std::fs::create_dir_all(game.join("game")).unwrap();
    std::fs::write(game.join("other.txt"), "mine").unwrap();
    let zip = temp.path().join("patch.zip");
    write_patch(&zip, &[("game/script.rpy", b"changed", Some("original"))]);
    let options = ApplyOptions {
        force: true,
        ..Default::default()
    };
    apply(&game, &zip, options, |_| {}).unwrap();
    std::fs::write(game.join("game/script.rpyc"), "compiled").unwrap();
    let report = rollback(&game, RollbackOptions::default()).unwrap();
    assert!(!game.join("game/script.rpy").exists());
    let named = |text: &String| text.starts_with("game/script.rpyc is still there");
    assert!(report.messages.iter().any(named), "{:?}", report.messages);
}

#[test]
fn undoing_a_patch_removes_the_compiled_picker_and_names_the_rest() {
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    std::fs::create_dir_all(game.join("game")).unwrap();
    std::fs::write(game.join("game/script.rpy"), "original").unwrap();
    let zip = temp.path().join("patch.zip");
    write_patch(
        &zip,
        &[
            ("game/script.rpy", b"changed", Some("original")),
            ("game/tl/es/script.rpy", b"translation", None),
            ("game/locust_languages.rpy", b"picker", None),
        ],
    );

    // A compiled menu that the player's copy had already is not of this patch.
    for ours in [false, true] {
        let options = ApplyOptions {
            force: true,
            ..Default::default()
        };
        apply(&game, &zip, options, |_| {}).unwrap();
        for script in ["script", "tl/es/script", "locust_languages"] {
            let compiled = game.join("game").join(script).with_extension("rpyc");
            std::fs::write(compiled, "compiled").unwrap();
        }

        let menu = game.join("game/locust_languages.rpyc");
        if ours {
            let mut bytes = b"compiled".to_vec();
            bytes.extend_from_slice(&Md5::digest("picker"));
            std::fs::write(&menu, bytes).unwrap();
        }
        let preview = preview_rollback(&game, RollbackOptions::default()).unwrap();
        let announced = |text: &String| text.contains("locust_languages.rpyc was compiled");
        assert_eq!(preview.messages.iter().any(announced), ours);

        let report = rollback(&game, RollbackOptions::default()).unwrap();
        assert_eq!(menu.exists(), !ours);
        // The game may have come with this one.
        assert!(game.join("game/tl/es/script.rpyc").exists());
        let named = |file: &str| report.messages.iter().any(|text| text.contains(file));
        assert!(named("game/locust_languages.rpyc"), "{:?}", report.messages);
        // The desktop looks for these words (`SCRIPT_LEFT` in PatchModal.tsx).
        assert!(named(
            "game/tl/es/script.rpyc is still there without its script."
        ));
        // The game compiles this one again: its script is the original now.
        assert!(!named("game/script.rpyc"), "{:?}", report.messages);
        let script = std::fs::read_to_string(game.join("game/script.rpy")).unwrap();
        assert_eq!(script, "original");
    }
}
