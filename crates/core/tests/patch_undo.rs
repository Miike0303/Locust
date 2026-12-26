//! An undo that was cut short leaves nothing that stops the next one.

use locust_core::database::sha256_hex;
use locust_core::patch::{
    apply, preview_rollback, rollback, ApplyOptions, PatchFileEntry, PatchManifest, PatchStatus,
    PatchStore, RollbackOptions,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
};

fn game() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    fs::write(dir.path().join("story.txt"), b"orig").unwrap();
    dir
}

/// Replaces `story.txt` and adds two files, in the new folders `tl/es` and `tl`.
fn patch(root: &Path) -> PathBuf {
    let entry = |path: &str, bytes: &[u8], original: Option<&[u8]>| PatchFileEntry {
        added: false,
        path: path.into(),
        size: bytes.len() as u64,
        patched_sha256: sha256_hex(bytes),
        original_sha256: original.map(sha256_hex),
    };
    let manifest = PatchManifest {
        game: None,
        schema_version: 1,
        patch_id: "undo".into(),
        game_name: "game".into(),
        engine: "html".into(),
        language: "es".into(),
        patch_version: "1.0.0".into(),
        generator_version: "0.1.0".into(),
        created_at: "now".into(),
        files: vec![
            entry("story.txt", b"PATCHED", Some(b"orig")),
            entry("tl/es/a.txt", b"ADDED", None),
            entry("tl/es.txt", b"ADDED", None),
        ],
    };
    let path = root.join("patch.zip");
    let mut zip = zip::ZipWriter::new(fs::File::create(&path).unwrap());
    let options = zip::write::SimpleFileOptions::default();
    zip.start_file("locust-patch.json", options).unwrap();
    zip.write_all(&serde_json::to_vec(&manifest).unwrap())
        .unwrap();
    for (name, bytes) in [
        ("story.txt", &b"PATCHED"[..]),
        ("tl/es/a.txt", b"ADDED"),
        ("tl/es.txt", b"ADDED"),
    ] {
        zip.start_file(name, options).unwrap();
        zip.write_all(bytes).unwrap();
    }
    zip.finish().unwrap();
    path
}

fn install(root: &Path) {
    apply(root, &patch(root), ApplyOptions::default(), |_| {}).unwrap();
    assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"PATCHED");
}

fn assert_undone(root: &Path) {
    assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"orig");
    assert!(!root.join("tl").exists());
    assert!(!root.join(".locust").exists());
}

/// What a process killed after the restore leaves: the originals are back and
/// the backup has its finished name, but the record is still there.
fn killed_after_the_restore(root: &Path) {
    fs::write(root.join("story.txt"), b"orig").unwrap();
    fs::remove_dir_all(root.join("tl")).unwrap();
    fs::rename(root.join(".locust/backup"), root.join(".locust/undone")).unwrap();
    fs::create_dir(root.join(".locust/.locust-stage-x")).unwrap();
    fs::write(root.join(".locust/.locust-stage-x/value"), b"half a record").unwrap();
}

#[test]
fn an_undo_killed_while_it_cleans_up_is_finished_by_the_next_one() {
    let dir = game();
    let root = dir.path();
    install(root);
    killed_after_the_restore(root);
    let store = PatchStore::new(root);
    assert!(root.join(".locust/receipt.json").is_file());
    assert_eq!(store.status().unwrap(), PatchStatus::NotPatched);
    rollback(root, RollbackOptions::default()).unwrap();
    assert_undone(root);
}

#[test]
fn a_patch_installs_after_an_undo_killed_while_it_cleaned_up() {
    let dir = game();
    let root = dir.path();
    install(root);
    killed_after_the_restore(root);
    install(root);
    assert!(matches!(
        PatchStore::new(root).status().unwrap(),
        PatchStatus::Patched(_)
    ));
    assert!(!root.join(".locust/undone").exists());
    rollback(root, RollbackOptions::default()).unwrap();
    assert_undone(root);
}

#[test]
fn an_empty_store_is_a_game_without_a_patch() {
    let dir = game();
    let root = dir.path();
    fs::create_dir(root.join(".locust")).unwrap();
    assert_eq!(
        PatchStore::new(root).status().unwrap(),
        PatchStatus::NotPatched
    );
    rollback(root, RollbackOptions::default()).unwrap();
    assert_undone(root);
}

#[test]
fn a_backup_without_records_is_still_unknown_and_kept() {
    let dir = game();
    let root = dir.path();
    let saved = root.join(".locust/backup/files/story.txt");
    fs::create_dir_all(saved.parent().unwrap()).unwrap();
    for kept in [
        &b"older"[..],
        b"orig and more",
        b"or\0x",
        b"\0\0\0\0\0",
        b"xx",
    ] {
        fs::write(&saved, kept).unwrap();
        assert_eq!(
            PatchStore::new(root).status().unwrap(),
            PatchStatus::Unknown
        );
        assert!(rollback(root, RollbackOptions::default()).is_err());
        assert_eq!(fs::read(&saved).unwrap(), kept);
    }
    // Only the last copy can be unfinished: with two, the game has other files.
    let second = saved.with_file_name("second.txt");
    fs::write(root.join("second.txt"), b"whole and a patch").unwrap();
    fs::write(&second, b"whole").unwrap();
    fs::write(&saved, b"or").unwrap();
    assert!(rollback(root, RollbackOptions::default()).is_err());
    assert_eq!(fs::read(&second).unwrap(), b"whole");
    fs::remove_file(&second).unwrap();
    // Nor is a store without any saved file a proof of anything.
    fs::remove_file(&saved).unwrap();
    assert!(rollback(root, RollbackOptions::default()).is_err());
}

/// The originals are saved before the first file of the game changes.
#[test]
fn an_install_killed_while_it_saved_the_originals_can_be_undone() {
    // The copy that was being written may be short, or have its full size
    // with zeros where nothing was written yet.
    for last in [&b"orig"[..], b"or", b"", b"or\0\0"] {
        let dir = game();
        let root = dir.path();
        fs::write(root.join("first.txt"), b"whole").unwrap();
        let files = root.join(".locust/backup/files");
        fs::create_dir_all(&files).unwrap();
        fs::write(files.join("first.txt"), b"whole").unwrap();
        fs::write(files.join("story.txt"), last).unwrap();

        let preview = preview_rollback(root, RollbackOptions::default()).unwrap();
        assert!(preview.messages[0].contains("before it changed the game"));
        assert!(files.exists(), "a preview changes nothing");
        let report = rollback(root, RollbackOptions::default()).unwrap();
        assert_eq!((report.restored, report.deleted), (0, 0));
        assert_eq!(fs::read(root.join("first.txt")).unwrap(), b"whole");
        assert_undone(root);
        install(root);
    }
}

#[test]
fn an_interrupted_install_leaves_no_empty_folder_after_the_undo() {
    let dir = game();
    let root = dir.path();
    let zip = patch(root);
    let interrupted = std::panic::catch_unwind(|| {
        apply(root, &zip, ApplyOptions::default(), |progress| {
            if progress.phase == "write" && progress.current == 3 {
                panic!("simulated interruption");
            }
        })
        .unwrap();
    });
    assert!(interrupted.is_err());
    assert!(root.join("tl/es/a.txt").is_file());
    assert!(matches!(
        PatchStore::new(root).status().unwrap(),
        PatchStatus::Interrupted(_)
    ));
    rollback(root, RollbackOptions::default()).unwrap();
    assert_undone(root);
}

#[cfg(windows)]
#[test]
fn a_store_in_use_never_loses_the_backup_before_the_record() {
    use std::os::windows::fs::OpenOptionsExt;
    for held in ["receipt.json", "backup/manifest.json", "z"] {
        let dir = game();
        let root = dir.path();
        install(root);
        fs::write(root.join(".locust/z"), b"something else").unwrap();
        let reader = fs::OpenOptions::new()
            .read(true)
            .share_mode(1 | 2) // no FILE_SHARE_DELETE
            .open(root.join(".locust").join(held))
            .unwrap();
        assert!(
            rollback(root, RollbackOptions::default()).is_err(),
            "{held}"
        );
        assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"orig", "{held}");
        // Whatever could not be deleted, the undo is still known to be over.
        assert_eq!(
            root.join(".locust/undone").is_dir(),
            held != "backup/manifest.json",
            "{held}"
        );
        drop(reader);
        rollback(root, RollbackOptions::default()).unwrap_or_else(|e| panic!("{held}: {e}"));
        assert_undone(root);
    }
}

/// A launcher script that loses its executable bit does not start any more.
#[cfg(unix)]
#[test]
fn installing_and_undoing_keep_the_permissions_of_a_game_file() {
    use std::os::unix::fs::PermissionsExt;
    let dir = game();
    let root = dir.path();
    let story = root.join("story.txt");
    let mode = || fs::metadata(&story).unwrap().permissions().mode() & 0o777;
    fs::set_permissions(&story, fs::Permissions::from_mode(0o755)).unwrap();
    install(root);
    assert_eq!(mode(), 0o755);
    // The undo restores the permissions of the original too.
    fs::set_permissions(&story, fs::Permissions::from_mode(0o600)).unwrap();
    rollback(root, RollbackOptions::default()).unwrap();
    assert_undone(root);
    assert_eq!(mode(), 0o755);
}

#[test]
fn a_forced_patch_over_a_game_without_one_of_its_files_can_be_undone() {
    for edited in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        fs::write(root.join("other.txt"), b"mine").unwrap();
        let force = ApplyOptions {
            force: true,
            ..Default::default()
        };
        apply(root, &patch(root), force, |_| {}).unwrap();
        assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"PATCHED");
        let options = if edited {
            fs::write(root.join("story.txt"), b"my notes").unwrap();
            let report = rollback(root, RollbackOptions::default()).unwrap();
            assert_eq!(report.aborted_edited, ["story.txt"]);
            assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"my notes");
            RollbackOptions {
                delete_modified_added: true,
            }
        } else {
            RollbackOptions::default()
        };
        rollback(root, options).unwrap();
        assert!(!root.join("story.txt").exists());
        assert!(!root.join("tl").exists());
        assert!(!root.join(".locust").exists());
        assert_eq!(fs::read(root.join("other.txt")).unwrap(), b"mine");
    }
}

fn forced(root: &Path) {
    let options = ApplyOptions {
        force: true,
        ..Default::default()
    };
    apply(root, &root.join("patch.zip"), options, |_| {}).unwrap();
}

#[test]
fn a_patch_forced_twice_over_a_game_without_one_of_its_files_can_be_undone() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    patch(root);
    forced(root);
    forced(root);
    rollback(root, RollbackOptions::default()).unwrap();
    assert!(!root.join("story.txt").exists());
    assert!(!root.join(".locust").exists());
}

/// As the "verify files" of a store does.
#[test]
fn undoing_a_forced_patch_never_deletes_an_original_put_back_since() {
    for again in [false, true] {
        for force in [false, true] {
            let dir = tempfile::tempdir().unwrap();
            let root = dir.path();
            patch(root);
            forced(root);
            fs::write(root.join("story.txt"), b"orig").unwrap();
            if again {
                forced(root);
            }
            let options = RollbackOptions {
                delete_modified_added: force,
            };
            let undone = rollback(root, options);
            let kept = if again {
                // Only the backup has the original, and it is not in its list.
                let error = undone.unwrap_err().to_string();
                assert!(error.contains("missing backup entry"), "{error}");
                root.join(".locust/backup/files/story.txt")
            } else {
                undone.unwrap();
                assert!(!root.join("tl").exists());
                root.join("story.txt")
            };
            assert_eq!(fs::read(kept).unwrap(), b"orig");
        }
    }
}

#[cfg(windows)]
#[test]
fn undoing_a_forced_patch_stops_at_a_file_that_it_cannot_read() {
    use std::os::windows::fs::OpenOptionsExt;
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    patch(root);
    forced(root);
    fs::write(root.join("story.txt"), b"orig").unwrap();
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(4) // it can be deleted, not read
        .open(root.join("story.txt"))
        .unwrap();
    let options = RollbackOptions {
        delete_modified_added: true,
    };
    let error = rollback(root, options.clone()).unwrap_err().to_string();
    assert!(error.contains("cannot read story.txt"), "{error}");
    drop(held);
    rollback(root, options).unwrap();
    assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"orig");
}

/// Without force every original was there, so one that is missing was lost.
#[test]
fn a_backup_that_lost_an_original_still_refuses_the_undo() {
    let dir = game();
    let root = dir.path();
    install(root);
    let path = root.join(".locust/backup/manifest.json");
    let mut manifest: serde_json::Value =
        serde_json::from_slice(&fs::read(&path).unwrap()).unwrap();
    manifest["files"] = serde_json::json!([]);
    fs::write(&path, serde_json::to_vec(&manifest).unwrap()).unwrap();
    let error = rollback(root, RollbackOptions::default()).unwrap_err();
    assert!(
        error.to_string().contains("missing backup entry"),
        "{error}"
    );
    assert_eq!(fs::read(root.join("story.txt")).unwrap(), b"PATCHED");
}
