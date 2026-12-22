use super::*;

fn direct_archive_revisions(root: &Path, archive: &Path, format: &str) {
    use locust_core::{backup::BackupManager, database::Database, extraction::inject_direct};
    let original = fs::read(archive).unwrap();
    let registry = crate::default_registry();
    let plugin = registry.get(format).unwrap();
    let db = Database::open_in_memory().unwrap();
    let backups = tempfile::tempdir().unwrap();
    let manager = BackupManager::new(backups.path().to_owned());
    let mut pristine = None;
    for prefix in ["TL ", "R2 "] {
        // Tyrano's archive writer source-checks the current payload. Refresh
        // locators/guards from that payload before testing another generation.
        let mut entries = plugin.extract(root).unwrap();
        assert!(!entries.is_empty());
        for entry in &mut entries {
            entry.translation = Some(format!("{prefix}{}", entry.source));
        }
        db.save_entries(&entries).unwrap();
        let report = inject_direct(&registry, &db, &manager, root, format, &["en".into()])
            .expect("archive Direct injection must recognize its retained staging backup");
        assert_eq!(report.strings_written, entries.len(), "{report:?}");
        assert_eq!(report.strings_skipped, 0, "{report:?}");
        assert_eq!(report.files_modified, 1);
        assert!(report.reports["en"].skip_reasons.is_empty());
        let extracted = plugin.extract(root).unwrap();
        assert_eq!(extracted.len(), entries.len());
        for entry in &entries {
            assert!(extracted
                .iter()
                .any(|out| Some(&out.source) == entry.translation.as_ref()));
        }
        assert!(
            walkdir::WalkDir::new(root).into_iter().all(|entry| {
                !entry
                    .unwrap()
                    .file_name()
                    .to_string_lossy()
                    .starts_with(".locust-stage-")
            }),
            "private staging must not survive a successful Direct injection"
        );
        let id = report.pristine_backup_id.unwrap();
        if let Some(first) = &pristine {
            assert_eq!(&id, first);
        } else {
            pristine = Some(id);
        }
    }
    manager.restore(&pristine.unwrap()).unwrap();
    assert_eq!(fs::read(archive).unwrap(), original);
}

#[test]
fn c121_asar_direct_revisions_exclude_private_backups() {
    let root = tempfile::tempdir().unwrap();
    let archive = root.path().join("resources").join("app.asar");
    fs::create_dir(archive.parent().unwrap()).unwrap();
    fs::write(
        &archive,
        crate::tyrano_asar::write_asar(&[(
            "data/scenario/main.ks".into(),
            b"Hello original.[p]\n".to_vec(),
        )])
        .unwrap(),
    )
    .unwrap();
    direct_archive_revisions(root.path(), &archive, "tyrano");
}

/// The selected game keeps its archive, so a second one in the translated copy
/// only doubles the size of what people share.
#[tokio::test]
async fn a_translated_copy_does_not_keep_the_previous_archive() {
    use locust_core::{
        backup::BackupManager, database::Database, extraction::MultiLangInjector,
        models::OutputMode,
    };
    use std::sync::Arc;
    let temp = tempfile::tempdir().unwrap();
    let game = temp.path().join("game");
    let archive = game.join("resources").join("app.asar");
    fs::create_dir_all(archive.parent().unwrap()).unwrap();
    // A folder of the game with a similar name is not ours.
    let foreign = format!(
        "resources/.locust-stage-{}/previous",
        "0b0f2c52-5c1e-4a53-9a55-0a3f3f1f8b11"
    );
    fs::create_dir(game.join(&foreign).parent().unwrap()).unwrap();
    fs::write(game.join(&foreign), b"of the game").unwrap();
    let script = b"Hello original.[p]\n".to_vec();
    let original = crate::tyrano_asar::write_asar(&[("data/scenario/main.ks".into(), script)]);
    fs::write(&archive, original.unwrap()).unwrap();
    let registry = Arc::new(crate::default_registry());
    let plugin = registry.get("tyrano").unwrap();
    let mut rows = plugin.extract(&game).unwrap();
    rows[0].translation = Some("Hola.[p]".into());
    let db = Arc::new(Database::open_in_memory().unwrap());
    db.save_entries(&rows).unwrap();
    let manager = Arc::new(BackupManager::new(temp.path().join("backups")));
    let output = temp.path().join("out");
    let (tx, _rx) = tokio::sync::mpsc::channel(20);
    let report = MultiLangInjector::new(registry.clone(), db, manager)
        .inject(
            &game,
            "tyrano",
            OutputMode::Replace,
            vec!["es".into()],
            Some(output.clone()),
            tx,
        )
        .await
        .unwrap();
    assert_eq!(report.reports["es"].strings_written, 1, "{report:?}");
    assert!(report.reports["es"].warnings.is_empty(), "{report:?}");
    let copy = output.join("game-es");
    let mut files: Vec<_> = walkdir::WalkDir::new(copy.join("resources"))
        .into_iter()
        .map(|entry| entry.unwrap().into_path())
        .filter(|path| path.is_file())
        .map(|path| path.strip_prefix(&copy).unwrap().to_path_buf())
        .collect();
    files.sort();
    assert_eq!(
        files,
        [PathBuf::from(&foreign), "resources/app.asar".into()]
    );
    assert_eq!(plugin.extract(&copy).unwrap()[0].source, "Hola.[p]");
}

#[test]
fn c121_nw_direct_revisions_exclude_private_backups() {
    let root = tempfile::tempdir().unwrap();
    let archive = root.path().join("package.nw");
    let mut writer = zip::ZipWriter::new(File::create(&archive).unwrap());
    writer
        .start_file(
            "data/scenario/main.ks",
            zip::write::SimpleFileOptions::default(),
        )
        .unwrap();
    writer.write_all(b"Hello original.[p]\n").unwrap();
    writer.finish().unwrap();
    direct_archive_revisions(root.path(), &archive, "tyrano");
}

#[test]
fn partial_write_failure_preserves_exact_original_and_recursive_sentinels() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let file = root.path().join("app.asar");
    fs::write(&file, b"original bytes").unwrap();
    fs::write(root.path().join("app.asar.locust-old"), b"unrelated").unwrap();
    let unowned = root.path().join(".locust-stage-other");
    fs::create_dir(&unowned).unwrap();
    fs::write(unowned.join("sentinel"), b"recursive").unwrap();
    assert!(Prepared::create(&lock, &file, |f| {
        f.write_all(b"partial")?;
        Err(std::io::Error::other("late write failure").into())
    })
    .is_err());
    assert_eq!(fs::read(file).unwrap(), b"original bytes");
    assert_eq!(
        fs::read(root.path().join("app.asar.locust-old")).unwrap(),
        b"unrelated"
    );
    assert_eq!(fs::read(unowned.join("sentinel")).unwrap(), b"recursive");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 3);
}

#[test]
fn streamed_partial_output_failure_never_installs_or_retains_staging() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let file = root.path().join("owned.pck");
    fs::write(&file, b"original bytes").unwrap();
    let error = replace_file_streamed(&lock, &file, |stage| {
        stage.write_all(b"partial new archive")?;
        Err(std::io::Error::other("injected after partial output").into())
    })
    .unwrap_err();
    assert!(error.to_string().contains("injected after partial output"));
    assert_eq!(fs::read(&file).unwrap(), b"original bytes");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    drop(lock);
}

#[test]
fn streamed_pck_verification_failure_preserves_original_without_install() {
    use crate::godot_pck::{read_index, rebuild, verify_rebuild};
    use md5::{Digest, Md5};
    use std::io::{Cursor, Seek, SeekFrom};

    // Independent one-record fixture: index ends at 148, payload starts at 160.
    let mut original = Vec::from(*b"GDPC");
    for word in [2u32, 4, 3, 0, 0] {
        original.extend(word.to_le_bytes());
    }
    original.extend(160u64.to_le_bytes());
    original.extend([0; 64]);
    original.extend(1u32.to_le_bytes());
    original.extend(8u32.to_le_bytes());
    original.extend(b"res://aa");
    original.extend(0u64.to_le_bytes());
    original.extend(3u64.to_le_bytes());
    original.extend(Md5::digest(b"old"));
    original.extend(0u32.to_le_bytes());
    original.resize(160, 0);
    original.extend(b"old");

    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let file = root.path().join("owned.pck");
    fs::write(&file, &original).unwrap();
    let error = replace_file_streamed(&lock, &file, |stage| {
        let mut source = Cursor::new(&original);
        let index = read_index(&mut source)?;
        let plan = rebuild(&mut source, &index, &[("res://aa", b"new")], &[], stage)?;
        stage.seek(SeekFrom::Start(160))?;
        stage.write_all(b"!")?;
        verify_rebuild(stage, &plan)?;
        Ok(())
    })
    .unwrap_err();
    assert!(error.to_string().contains("MD5"));
    assert_eq!(fs::read(&file).unwrap(), original);
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
    drop(lock);
}

#[test]
fn streamed_success_retains_previous_and_closes_staging_before_install() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let file = root.path().join("owned.pck");
    fs::write(&file, b"previous").unwrap();
    let backup = replace_file_streamed(&lock, &file, |stage| {
        stage.write_all(b"new")?;
        Ok(())
    })
    .unwrap();
    assert_eq!(fs::read(&file).unwrap(), b"new");
    assert_eq!(fs::read(backup).unwrap(), b"previous");
    drop(lock);
}

fn prepare(lock: &GameLock, file: &Path, bytes: &[u8]) -> Prepared {
    Prepared::create(lock, file, |f| {
        f.write_all(bytes)?;
        Ok(())
    })
    .unwrap()
}

#[test]
fn later_install_failure_restores_all_earlier_files_exactly() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let payload = root.path().join("unpacked.ks");
    let archive = root.path().join("app.asar");
    fs::write(&payload, b"old payload").unwrap();
    fs::write(&archive, b"old header").unwrap();
    let ready = vec![
        prepare(&lock, &payload, b"long new payload"),
        prepare(&lock, &archive, b"new header"),
    ];
    assert!(commit(&lock, ready, |i, _| if i == 1 {
        Err(std::io::Error::other("second install failed").into())
    } else {
        Ok(())
    })
    .is_err());
    assert_eq!(fs::read(payload).unwrap(), b"old payload");
    assert_eq!(fs::read(archive).unwrap(), b"old header");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn later_preparation_failure_never_mutates_first_destination() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let first = root.path().join("first");
    let invalid = root.path().join("directory");
    fs::write(&first, b"original").unwrap();
    fs::create_dir(&invalid).unwrap();
    fs::write(invalid.join("sentinel"), b"recursive").unwrap();
    assert!(replace_files(
        &lock,
        &[
            (first.clone(), b"replacement".to_vec()),
            (invalid.clone(), b"bad".to_vec())
        ]
    )
    .is_err());
    assert_eq!(fs::read(first).unwrap(), b"original");
    assert_eq!(fs::read(invalid.join("sentinel")).unwrap(), b"recursive");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn repeated_generations_preserve_distinct_extensionless_backups() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let file = root.path().join("package.nw");
    fs::write(&file, b"zero").unwrap();
    let first = replace_files(&lock, &[(file.clone(), b"one".to_vec())]).unwrap();
    let second = replace_files(&lock, &[(file.clone(), b"two".to_vec())]).unwrap();
    assert_ne!(first, second);
    assert_eq!(fs::read(&first[0]).unwrap(), b"zero");
    assert_eq!(fs::read(&second[0]).unwrap(), b"one");
    assert!(first[0].extension().is_none());
    assert_eq!(fs::read(file).unwrap(), b"two");
}

#[test]
fn duplicate_target_rejection_does_not_write() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let file = root.path().join("app.asar");
    fs::write(&file, b"original").unwrap();
    assert!(replace_files(
        &lock,
        &[
            (file.clone(), b"one".to_vec()),
            (file.clone(), b"two".to_vec())
        ]
    )
    .is_err());
    assert_eq!(fs::read(file).unwrap(), b"original");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 1);
}

#[test]
fn failed_real_install_restores_current_and_earlier_destinations() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let first = root.path().join("unpacked.ks");
    let second = root.path().join("app.asar");
    fs::write(&first, b"old script").unwrap();
    fs::write(&second, b"old header").unwrap();
    let prepared = vec![
        prepare(&lock, &first, b"new script"),
        prepare(&lock, &second, b"new header"),
    ];
    let missing = prepared[1].stage.child("replacement");
    assert!(commit(&lock, prepared, |i, _| {
        if i == 1 {
            fs::remove_file(&missing)?;
        }
        Ok(())
    })
    .is_err());
    assert_eq!(fs::read(first).unwrap(), b"old script");
    assert_eq!(fs::read(second).unwrap(), b"old header");
    assert_eq!(fs::read_dir(root.path()).unwrap().count(), 2);
}

#[test]
fn failed_restoration_reports_and_retains_exact_original_without_deleting_foreign_directory() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let first = root.path().join("unpacked.ks");
    let second = root.path().join("app.asar");
    fs::write(&first, b"recoverable original").unwrap();
    fs::write(&second, b"original header").unwrap();
    let prepared = vec![
        prepare(&lock, &first, b"replacement"),
        prepare(&lock, &second, b"new header"),
    ];
    let recovery = prepared[0].stage.child("previous");
    let error = commit(&lock, prepared, |i, _| {
        if i == 1 {
            // Simulate an uncooperative writer replacing our installed output.
            fs::remove_file(&first)?;
            fs::create_dir(&first)?;
            fs::write(first.join("sentinel"), b"foreign directory")?;
            return Err(std::io::Error::other("later install failed").into());
        }
        Ok(())
    })
    .unwrap_err()
    .to_string();
    assert!(error.contains("rollback incomplete"));
    assert!(error.contains(&recovery.display().to_string()));
    assert_eq!(fs::read(recovery).unwrap(), b"recoverable original");
    assert_eq!(
        fs::read(first.join("sentinel")).unwrap(),
        b"foreign directory"
    );
    assert_eq!(fs::read(second).unwrap(), b"original header");
}

#[test]
fn both_plugins_share_core_game_lock_across_processes() {
    use locust_core::extraction::FormatPlugin;
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    assert!(crate::tyrano::TyranoPlugin::new()
        .inject(root.path(), &[])
        .unwrap_err()
        .to_string()
        .contains("game busy"));
    assert!(crate::yuris::YurisPlugin::new()
        .inject(root.path(), &[])
        .unwrap_err()
        .to_string()
        .contains("game busy"));
    let child = std::process::Command::new(std::env::current_exe().unwrap())
        .args([
            "--exact",
            "archive_replace::tests::lock_child",
            "--ignored",
            "--nocapture",
        ])
        .env("LOCUST_ARCHIVE_LOCK_TEST_ROOT", root.path())
        .output()
        .unwrap();
    assert!(
        child.status.success(),
        "{} {}",
        String::from_utf8_lossy(&child.stdout),
        String::from_utf8_lossy(&child.stderr)
    );
    drop(lock);
    assert_eq!(
        crate::tyrano::TyranoPlugin::new()
            .inject(root.path(), &[])
            .unwrap()
            .files_modified,
        0
    );
    assert_eq!(
        crate::yuris::YurisPlugin::new()
            .inject(root.path(), &[])
            .unwrap()
            .files_modified,
        0
    );
}

#[test]
#[ignore = "subprocess entrypoint executed by both_plugins_share_core_game_lock_across_processes"]
fn lock_child() {
    use locust_core::extraction::FormatPlugin;
    let root = PathBuf::from(std::env::var_os("LOCUST_ARCHIVE_LOCK_TEST_ROOT").unwrap());
    assert!(crate::tyrano::TyranoPlugin::new()
        .inject(&root, &[])
        .unwrap_err()
        .to_string()
        .contains("game busy"));
    assert!(crate::yuris::YurisPlugin::new()
        .inject(&root, &[])
        .unwrap_err()
        .to_string()
        .contains("game busy"));
}

#[cfg(any(unix, windows))]
#[test]
fn linked_destination_rejected_and_unrelated_target_preserved() {
    let root = tempfile::tempdir().unwrap();
    let lock = GameLock::acquire(root.path()).unwrap();
    let target = root.path().join("user");
    let file = root.path().join("game.ypf");
    fs::write(&target, b"user bytes").unwrap();
    #[cfg(windows)]
    let result = std::os::windows::fs::symlink_file(&target, &file);
    #[cfg(unix)]
    let result = std::os::unix::fs::symlink(&target, &file);
    if let Err(error) = result {
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        eprintln!("symlink creation unavailable on this host: {error}");
        return;
    }
    assert!(replace_files(&lock, &[(file.clone(), b"new".to_vec())]).is_err());
    assert!(fs::symlink_metadata(file).unwrap().file_type().is_symlink());
    assert_eq!(fs::read(target).unwrap(), b"user bytes");
}
