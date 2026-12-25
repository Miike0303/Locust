//! What stands in the way of an undo never leaves the game half undone.

use locust_core::database::sha256_hex;
use locust_core::patch::{
    apply, preview_rollback, rollback, ApplyOptions, PatchFileEntry, PatchManifest, RollbackOptions,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

const ORIG: Option<&[u8]> = Some(b"orig");
const FORCE: RollbackOptions = RollbackOptions {
    delete_modified_added: true,
};

fn patch(root: &Path, files: &[(&str, Option<&[u8]>)]) -> PathBuf {
    let manifest = PatchManifest {
        game: None,
        schema_version: 1,
        patch_id: "blocked".into(),
        game_name: "game".into(),
        engine: "html".into(),
        language: "es".into(),
        patch_version: "1.0.0".into(),
        generator_version: "0.1.0".into(),
        created_at: "now".into(),
        files: files
            .iter()
            .map(|(path, original)| PatchFileEntry {
                added: false,
                path: path.to_string(),
                size: 7,
                patched_sha256: sha256_hex(b"PATCHED"),
                original_sha256: original.map(sha256_hex),
            })
            .collect(),
    };
    let path = root.join("patch.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("locust-patch.json", options).unwrap();
    zip.write_all(&serde_json::to_vec(&manifest).unwrap())
        .unwrap();
    for (name, _) in files {
        zip.start_file(*name, options).unwrap();
        zip.write_all(b"PATCHED").unwrap();
    }
    zip.finish().unwrap();
    path
}

/// A game whose patch replaced `app/data.txt` and `story.txt` and added two files.
fn installed() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("app")).unwrap();
    fs::write(root.join("app/data.txt"), b"orig").unwrap();
    fs::write(root.join("story.txt"), b"orig").unwrap();
    let files = [
        ("story.txt", ORIG),
        ("app/data.txt", ORIG),
        ("tl/0.txt", None),
        ("tl/a.txt", None),
    ];
    apply(root, &patch(root, &files), ApplyOptions::default(), |_| {}).unwrap();
    assert_still_installed(root);
    dir
}

fn assert_still_installed(root: &Path) {
    assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"PATCHED");
    assert!(root.join("tl/0.txt").is_file() && root.join("tl/a.txt").is_file());
    assert!(root.join(".locust/receipt.json").is_file());
}

fn assert_undone(root: &Path) {
    assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"orig");
    assert_eq!(fs::read(root.join("app/data.txt")).unwrap(), b"orig");
    assert!(!root.join("tl").exists());
    assert!(!root.join(".locust").exists());
}

#[test]
fn added_files_that_the_system_cannot_name_do_not_stop_an_undo() {
    let dir = installed();
    let root = dir.path();
    // What an older version recorded before it failed to create the files.
    let receipt = root.join(".locust/receipt.json");
    let mut json: serde_json::Value = serde_json::from_slice(&fs::read(&receipt).unwrap()).unwrap();
    let long = "a".repeat(300);
    for path in ["tl/what?.txt".to_string(), format!("tl/{long}/b.txt"), long] {
        let mut file = json["added"][0].clone();
        file["path"] = path.into();
        json["added"].as_array_mut().unwrap().push(file);
    }
    fs::write(&receipt, serde_json::to_vec(&json).unwrap()).unwrap();
    preview_rollback(root, RollbackOptions::default()).unwrap();
    let report = rollback(root, RollbackOptions::default()).unwrap();
    assert_eq!((report.restored, report.deleted), (2, 2));
    assert_undone(root);
}

#[test]
fn a_file_in_place_of_a_folder_is_reported_before_the_undo_changes_anything() {
    let dir = installed();
    let root = dir.path();
    fs::remove_dir_all(root.join("app")).unwrap();
    fs::write(root.join("app"), b"packed by an update").unwrap();
    for options in [RollbackOptions::default(), FORCE] {
        for run in [preview_rollback, rollback] {
            let error = run(root, options.clone()).unwrap_err().to_string();
            assert!(error.contains("app/data.txt"), "{error}");
            assert!(error.contains("nothing was changed"), "{error}");
            assert_still_installed(root);
        }
    }
    fs::remove_file(root.join("app")).unwrap();
    rollback(root, RollbackOptions::default()).unwrap();
    assert_undone(root);
}

#[test]
fn an_undo_after_an_update_of_the_game_needs_force() {
    let dir = installed();
    let root = dir.path();
    fs::write(root.join("story.txt"), b"version 2").unwrap();
    for run in [preview_rollback, rollback] {
        let error = run(root, RollbackOptions::default())
            .unwrap_err()
            .to_string();
        assert!(
            error.contains("1 file(s) changed after the patch was installed"),
            "{error}"
        );
        assert!(error.contains("story.txt") && !error.contains("data.txt"));
        assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"version 2");
        assert_eq!(fs::read(root.join("app/data.txt")).unwrap(), b"PATCHED");
        assert!(root.join("tl/0.txt").is_file() && root.join(".locust/receipt.json").is_file());
    }
    let preview = preview_rollback(root, FORCE).unwrap();
    let report = rollback(root, FORCE).unwrap();
    for messages in [preview.messages, report.messages] {
        assert!(
            messages.iter().any(|text| text.contains("story.txt")),
            "{messages:?}"
        );
    }
    assert_undone(root);
}

#[test]
fn an_undo_goes_on_when_the_files_are_the_original_ones_gone_or_compiled_again() {
    let files = [
        ("story.txt", ORIG),
        ("app/data.txt", ORIG),
        ("story.rpyc", ORIG),
    ];
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::create_dir(root.join("app")).unwrap();
    for (name, _) in files {
        fs::write(root.join(name), b"orig").unwrap();
    }
    apply(root, &patch(root, &files), ApplyOptions::default(), |_| {}).unwrap();
    fs::write(root.join("story.rpy"), b"script").unwrap();
    // An earlier undo stopped after the first file, and Ren'Py wrote its own again.
    fs::write(root.join("story.txt"), b"orig").unwrap();
    fs::remove_file(root.join("app/data.txt")).unwrap();
    fs::write(root.join("story.rpyc"), b"compiled by the game").unwrap();
    rollback(root, RollbackOptions::default()).unwrap();
    for (name, _) in files {
        assert_eq!(fs::read(root.join(name)).unwrap(), b"orig", "{name}");
    }
}

#[test]
fn a_compiled_script_without_its_source_is_a_file_like_any_other() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("story.rpyc"), b"orig").unwrap();
    let zip = patch(root, &[("story.rpyc", ORIG)]);
    apply(root, &zip, ApplyOptions::default(), |_| {}).unwrap();
    fs::write(root.join("story.rpyc"), b"version 2").unwrap();
    let error = rollback(root, RollbackOptions::default()).unwrap_err();
    assert!(error.to_string().contains("story.rpyc"), "{error}");
    assert_eq!(fs::read(root.join("story.rpyc")).unwrap(), b"version 2");
}

/// The undo deletes what the patch added before it restores the rest.
#[test]
fn an_undo_that_was_cut_goes_on_after_the_added_script_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    fs::write(root.join("story.rpyc"), b"orig").unwrap();
    let zip = patch(root, &[("story.rpyc", ORIG), ("story.rpy", None)]);
    apply(root, &zip, ApplyOptions::default(), |_| {}).unwrap();
    fs::write(root.join("story.rpyc"), b"compiled by the game").unwrap();
    fs::remove_file(root.join("story.rpy")).unwrap();
    rollback(root, RollbackOptions::default()).unwrap();
    assert_eq!(fs::read(root.join("story.rpyc")).unwrap(), b"orig");
}

/// A launcher can repair or update the game after an install that did not end.
#[test]
fn an_undo_of_an_interrupted_install_asks_for_updated_files_too() {
    let files = [("a.txt", ORIG), ("b.txt", ORIG), ("c.txt", ORIG)];
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (name, _) in files {
        fs::write(root.join(name), b"orig").unwrap();
    }
    let zip = patch(root, &files);
    let interrupted = std::panic::catch_unwind(|| {
        apply(root, &zip, ApplyOptions::default(), |progress| {
            if progress.phase == "write" && progress.current == 2 {
                panic!("simulated interruption");
            }
        })
    });
    assert!(interrupted.is_err());
    fs::write(root.join("a.txt"), b"version 2").unwrap();
    for run in [preview_rollback, rollback] {
        let error = run(root, RollbackOptions::default()).unwrap_err();
        assert!(error.to_string().contains("a.txt"), "{error}");
        assert_eq!(fs::read(root.join("a.txt")).unwrap(), b"version 2");
    }
    let report = rollback(root, FORCE).unwrap();
    assert!(report.messages.iter().any(|text| text.contains("a.txt")));
    for (name, _) in files {
        assert_eq!(fs::read(root.join(name)).unwrap(), b"orig", "{name}");
    }
}

// Windows already took this for "not there"; Unix reports it in another way.
#[test]
fn a_file_in_place_of_the_folder_of_an_added_file_does_not_stop_an_undo() {
    let dir = installed();
    let root = dir.path();
    fs::remove_dir_all(root.join("tl")).unwrap();
    fs::write(root.join("tl"), b"of the user").unwrap();
    rollback(root, RollbackOptions::default()).unwrap();
    assert_eq!(fs::read(root.join("tl")).unwrap(), b"of the user");
    fs::remove_file(root.join("tl")).unwrap();
    assert_undone(root);
}

/// The undo waits for a file that another program holds. What that program saved
/// meanwhile is an edit like any other.
#[cfg(windows)]
#[test]
fn an_edit_saved_while_the_undo_waits_is_kept() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = installed();
    let root = dir.path();
    let file = root.join("tl/0.txt");
    let mut options = fs::OpenOptions::new();
    options.read(true).write(true).share_mode(1 | 2); // no FILE_SHARE_DELETE
    let mut editor = options.open(&file).unwrap();
    let saving = std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(220));
        editor.write_all(b"MY TEXT").unwrap();
    });
    let result = rollback(root, RollbackOptions::default());
    saving.join().unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"MY TEXT");
    match result {
        Err(error) => assert!(error.to_string().contains("changed meanwhile"), "{error}"),
        // A slow machine: the edit was there before the undo looked.
        Ok(report) => assert_eq!(report.aborted_edited, ["tl/0.txt"]),
    }
    assert!(root.join(".locust/receipt.json").is_file());
}

#[cfg(windows)]
#[test]
fn an_added_file_that_cannot_be_read_counts_as_edited() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = installed();
    let root = dir.path();
    let open = |share| {
        let mut options = fs::OpenOptions::new();
        options.read(true).share_mode(share);
        options.open(root.join("tl/a.txt")).unwrap()
    };
    let blocked = open(0);
    let report = rollback(root, RollbackOptions::default()).unwrap();
    assert_eq!(report.aborted_edited, ["tl/a.txt"]);
    assert!(
        report.messages.iter().any(|m| m.contains("cannot be read")),
        "{:?}",
        report.messages
    );
    assert_still_installed(root);
    // It cannot be deleted either: the error names it, and nothing else changed.
    let error = rollback(root, FORCE).unwrap_err().to_string();
    assert!(error.contains("cannot delete tl/a.txt"), "{error}");
    assert_still_installed(root);
    drop(blocked);
    // FILE_SHARE_DELETE: it can be deleted, but not read.
    let unreadable = open(4);
    let report = rollback(root, FORCE).unwrap();
    assert_eq!(report.torn_deleted, ["tl/a.txt"]);
    drop(unreadable);
    assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"orig");
    assert!(!root.join("tl/a.txt").exists());
}

#[cfg(windows)]
#[test]
fn a_patch_with_a_name_that_windows_cannot_create_is_refused_before_it_changes_anything() {
    let long = format!("new/{}.txt", "a".repeat(252));
    for name in [
        "new/what?.txt",
        "new/a|b.txt",
        "new/Icon\r",
        &long,
        "LOCUST~1/backup/x.txt",
    ] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("story.txt"), b"orig").unwrap();
        let zip = patch(root, &[("story.txt", ORIG), (name, None)]);
        let error = apply(root, &zip, ApplyOptions::default(), |_| {}).unwrap_err();
        assert!(error.to_string().contains("unsafe zip entry"), "{error}");
        assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"orig");
        assert!(!root.join(".locust").exists(), "{name}");
    }
}
