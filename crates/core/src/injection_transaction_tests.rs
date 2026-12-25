use super::*;
use crate::{
    backup::BackupManager,
    database::Database,
    extraction::{inject_direct, FormatPlugin, FormatRegistry},
    models::StringEntry,
};
use std::sync::atomic::{AtomicBool, Ordering};

fn fixture() -> tempfile::TempDir {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("game");
    fs::create_dir_all(root.join("data")).unwrap();
    fs::create_dir(root.join(".locust")).unwrap();
    fs::write(root.join(".locust/sentinel"), b"patch metadata").unwrap();
    fs::write(root.join("data/a.bin"), b"original payload").unwrap();
    fs::write(root.join("data/header.bin"), b"original header").unwrap();
    fs::write(root.join("keep.bin"), b"unrelated original").unwrap();
    outer
}

fn snapshot(root: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    walkdir::WalkDir::new(root)
        .into_iter()
        .filter_entry(|e| e.file_name() != STORE_DIR)
        .map(|e| e.unwrap())
        .filter(|e| e.file_type().is_file())
        .map(|e| {
            (
                e.path().strip_prefix(root).unwrap().to_owned(),
                fs::read(e.path()).unwrap(),
            )
        })
        .collect()
}

fn plugin(work: &Path, _: &Path) -> Result<InjectionReport> {
    // A plugin that holds its own non-reentrant lock must work in the copy.
    let _lock = GameLock::acquire(work)?;
    fs::write(work.join("data/a.bin"), b"translated payload")?;
    fs::write(work.join("data/header.bin"), b"translated header")?;
    fs::create_dir(work.join("new"))?;
    fs::create_dir(work.join("empty"))?;
    fs::write(work.join("new/added.bin"), b"new translation")?;
    Ok(InjectionReport {
        skip_reasons: BTreeMap::new(),
        files_modified: 99,
        strings_written: 2,
        strings_skipped: 0,
        warnings: vec![],
        files_written: vec![],
    })
}

fn interrupted(root: &Path, step: Step) {
    let result = run_with_hook(
        root,
        "fixture",
        Some("es"),
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |current| {
            if current == step {
                Err(error("injected interruption"))
            } else {
                Ok(())
            }
        },
    );
    assert!(result.is_err());
}

fn initialization_remnant(root: &Path) -> PathBuf {
    let root = root.canonicalize().unwrap();
    let store = root.join(STORE_DIR);
    fs::create_dir_all(store.join("operations")).unwrap();
    fs::write(
        store.join("store.json"),
        serde_json::to_vec(&StoreMarker {
            schema_version: SCHEMA,
            kind: "locust-injection-store".into(),
            game_root: root,
        })
        .unwrap(),
    )
    .unwrap();
    let directory = store
        .join("operations")
        .join(uuid::Uuid::new_v4().to_string());
    fs::create_dir(&directory).unwrap();
    directory
}

#[test]
fn initialization_remnant_history_is_readable_without_applied_evidence() {
    let outer = fixture();
    let root = outer.path().join("game");
    let remnant = initialization_remnant(&root);
    let status =
        game_status(&root).expect("an empty initialization remnant is not corrupt history");
    assert!(!status.injection_pending);
    assert!(status.injections.is_empty());
    assert!(remnant.is_dir(), "history inspection must remain read-only");
}

#[test]
fn initialization_remnant_recovery_inspection_is_readable() {
    let outer = fixture();
    let root = outer.path().join("game");
    let remnant = initialization_remnant(&root);
    let inspection = status(&root).expect("initialization must not block recovery inspection");
    assert!(inspection.pending.is_none());
    assert!(inspection.applied.is_empty());
    assert!(remnant.is_dir());
}

#[test]
fn initialization_remnant_backup_restore_succeeds_before_recovery() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let manager = BackupManager::new(outer.path().join("backups"));
    let backup = manager.create_backup(&root).unwrap();
    let remnant = initialization_remnant(&root);
    fs::write(root.join("keep.bin"), b"changed after backup").unwrap();
    manager.preview_restore(&backup.id).unwrap();
    manager.restore(&backup.id).unwrap();
    assert_eq!(snapshot(&root), before);
    assert!(
        remnant.is_dir(),
        "restore must leave journal cleanup to recovery"
    );
}

#[test]
fn initialization_remnant_recovery_cleans_only_the_empty_directory() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let remnant = initialization_remnant(&root);
    let report = recover(&root, Default::default()).unwrap();
    assert!(
        !remnant.exists(),
        "recovery must remove the initialization remnant"
    );
    assert!(report.transaction_id.is_none());
    assert_eq!((report.restored, report.removed), (0, 0));
    assert_eq!(snapshot(&root), before);
    assert_eq!(recover(&root, Default::default()).unwrap().restored, 0);
}

#[test]
fn initialization_remnant_with_plan_fails_closed_before_restore_or_cleanup() {
    let outer = fixture();
    let root = outer.path().join("game");
    let manager = BackupManager::new(outer.path().join("backups"));
    let backup = manager.create_backup(&root).unwrap();
    let remnant = initialization_remnant(&root);
    fs::write(remnant.join("plan.json"), b"{}").unwrap();
    fs::write(root.join("keep.bin"), b"must survive refused restore").unwrap();
    let before = snapshot(&root);
    assert!(game_status(&root).is_err());
    assert!(status(&root).is_err());
    assert!(manager.preview_restore(&backup.id).is_err());
    assert!(manager.restore(&backup.id).is_err());
    assert!(recover(&root, Default::default()).is_err());
    assert_eq!(snapshot(&root), before);
    assert_eq!(fs::read(remnant.join("plan.json")).unwrap(), b"{}");
}

#[test]
fn initialization_remnant_referenced_by_active_fails_closed() {
    let outer = fixture();
    let root = outer.path().join("game");
    let remnant = initialization_remnant(&root);
    fs::write(
        root.join(STORE_DIR).join("active.json"),
        serde_json::to_vec(&Active {
            mode: Some(InjectionMode::Direct),
            schema_version: SCHEMA,
            transaction_id: remnant.file_name().unwrap().to_str().unwrap().into(),
            game_root: root.canonicalize().unwrap(),
            format: "fixture".into(),
            language: None,
        })
        .unwrap(),
    )
    .unwrap();
    assert!(game_status(&root).is_err());
    assert!(remnant.is_dir());
}

#[test]
fn initialization_remnant_cleanup_is_idempotent_and_preserves_game_bytes() {
    let outer = fixture();
    let root = outer.path().join("game").canonicalize().unwrap();
    let before = snapshot(&root);
    let remnant = initialization_remnant(&root);
    let mut messages = Vec::new();
    cleanup_initialization_remnants(&root, &mut messages).unwrap();
    assert!(!remnant.exists());
    assert_eq!(snapshot(&root), before);
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0],
        format!(
            "removed empty injection initialization remnant: {}",
            display_path(&remnant).display()
        )
    );
    messages.clear();
    cleanup_initialization_remnants(&root, &mut messages).unwrap();
    assert!(messages.is_empty());
}

#[test]
fn initialization_remnant_malformed_history_is_never_ignored_or_cleaned() {
    for kind in [
        "plan",
        "originals",
        "unknown",
        "phase",
        "identity",
        "file",
        "name",
    ] {
        let outer = fixture();
        let root = outer.path().join("game").canonicalize().unwrap();
        let empty = initialization_remnant(&root);
        let directory = initialization_remnant(&root);
        match kind {
            "plan" => fs::write(directory.join("plan.json"), b"{}"),
            "originals" => fs::create_dir(directory.join("originals")),
            "unknown" => fs::write(directory.join("unknown.bin"), b"preserve me"),
            "phase" => fs::write(directory.join("phase.json"), b"broken JSON"),
            "identity" => fs::write(directory.join("identity.json"), b"{}"),
            "file" => {
                fs::remove_dir(&directory).unwrap();
                fs::write(&directory, b"not an operation directory")
            }
            "name" => fs::rename(&directory, directory.with_file_name("unknown-operation")),
            _ => unreachable!(),
        }
        .unwrap();
        assert!(game_status(&root).is_err(), "{kind}");
        let mut messages = Vec::new();
        assert!(
            cleanup_initialization_remnants(&root, &mut messages).is_err(),
            "{kind}"
        );
        assert!(messages.is_empty(), "{kind}");
        assert!(empty.is_dir(), "preflight must precede all cleanup: {kind}");
        assert_eq!(
            fs::read_dir(root.join(STORE_DIR).join("operations"))
                .unwrap()
                .count(),
            2
        );
    }
}

#[test]
fn initialization_remnant_unpublished_metadata_is_reported_and_never_applied() {
    let outer = fixture();
    let root = outer.path().join("game").canonicalize().unwrap();
    let empty = initialization_remnant(&root);
    let staged = empty.with_file_name(format!(".locust-stage-{}", uuid::Uuid::new_v4()));
    fs::rename(&empty, &staged).unwrap();
    // Termination can leave either metadata file only partly written.
    fs::write(staged.join("phase.json"), b"\"prepar").unwrap();
    fs::write(staged.join("identity.json"), b"{").unwrap();
    assert!(game_status(&root).unwrap().injections.is_empty());
    let mut messages = Vec::new();
    cleanup_initialization_remnants(&root, &mut messages).unwrap();
    assert_eq!(messages.len(), 1);
    assert_eq!(
        messages[0],
        format!(
            "kept removable injection initialization remnant: {}",
            display_path(&staged).display()
        )
    );
    assert!(
        staged.is_dir(),
        "nonempty remnants are reported for removal"
    );
    fs::write(staged.join("plan.json"), b"{}").unwrap();
    assert!(game_status(&root).is_err());
    assert!(cleanup_initialization_remnants(&root, &mut Vec::new()).is_err());
}

#[test]
fn initialization_remnant_publication_during_history_scan_is_readable() {
    let outer = fixture();
    let root = outer.path().join("game").canonicalize().unwrap();
    let directory = initialization_remnant(&root);
    let staged = directory.with_file_name(format!(".locust-stage-{}", uuid::Uuid::new_v4()));
    fs::rename(&directory, &staged).unwrap();
    fs::write(staged.join("phase.json"), b"\"preparing\"").unwrap();
    let entry = fs::read_dir(staged.parent().unwrap())
        .unwrap()
        .next()
        .unwrap()
        .unwrap();
    // A metadata-only status reader may enumerate just before publication.
    fs::rename(&staged, &directory).unwrap();
    assert!(history_phase(&root, &entry).unwrap().is_none());
    assert!(game_status(&root).unwrap().injections.is_empty());
}

#[test]
fn initialization_remnant_publication_exposes_both_metadata_files_together() {
    let outer = fixture();
    let root = outer.path().join("game").canonicalize().unwrap();
    let directory = initialization_remnant(&root);
    fs::remove_dir(&directory).unwrap();
    let active = Active {
        mode: Some(InjectionMode::Direct),
        schema_version: SCHEMA,
        transaction_id: directory.file_name().unwrap().to_str().unwrap().into(),
        game_root: root.clone(),
        format: "fixture".into(),
        language: Some("es".into()),
    };
    let mut reached = Vec::new();
    let operation = initialize_operation(&root, active, &mut |step| {
        reached.push(step);
        assert!(game_status(&root)?.injections.is_empty());
        if step == Step::OperationPublished {
            assert_eq!(
                read::<Phase>(&directory.join("phase.json"))?,
                Phase::Preparing
            );
            assert_eq!(
                read::<Active>(&directory.join("identity.json"))?.game_root,
                root
            );
        } else {
            assert!(
                !directory.exists(),
                "operation appeared before initialization: {step:?}"
            );
        }
        assert!(!root.join(STORE_DIR).join("active.json").exists());
        Ok(())
    })
    .unwrap();
    assert_eq!(operation.directory, directory);
    assert_eq!(
        reached,
        [
            Step::OperationCreated,
            Step::OperationPrepared,
            Step::OperationPublished
        ]
    );
    assert_eq!(
        fs::read_dir(directory.parent().unwrap()).unwrap().count(),
        1
    );
}

#[test]
fn initialization_remnant_creation_hook_never_exposes_an_incomplete_operation() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let mut reached = false;
    let result = run_with_hook(
        &root,
        "fixture",
        None,
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| {
            if step == Step::OperationCreated {
                reached = true;
                let status = game_status(&root)
                    .expect("readers must work at the operation creation boundary");
                assert!(status.injections.is_empty());
                assert!(!status.injection_pending);
                for entry in fs::read_dir(root.join(STORE_DIR).join("operations"))? {
                    let entry = entry?;
                    if uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok() {
                        assert!(entry.path().join("phase.json").is_file());
                        assert!(entry.path().join("identity.json").is_file());
                    }
                }
                return Err(error("interrupted at operation creation"));
            }
            Ok(())
        },
    );
    assert!(
        reached,
        "the operation creation hook must be reached: {result:?}"
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("interrupted at operation creation"));
    assert_eq!(snapshot(&root), before);
    assert!(status(&root).unwrap().pending.is_none());
    recover(&root, Default::default()).unwrap();
    run(&root, "fixture", None, || Ok(()), plugin, |_| Ok(())).unwrap();
    assert_eq!(game_status(&root).unwrap().injections.len(), 1);
}

#[test]
fn noop_retention_rejects_live_changes_hidden_by_an_empty_plan() {
    let outer = fixture();
    let root = outer.path().join("game");
    let manager = BackupManager::new(outer.path().join("backups"));
    let recorded = AtomicBool::new(false);
    let result = run_with_hook(
        &root,
        "fixture",
        Some("es"),
        || manager.create_backup(&root),
        |_, _| {
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 0,
                strings_written: 0,
                strings_skipped: 0,
                warnings: vec![],
                files_written: vec![],
            })
        },
        |_| {
            recorded.store(true, Ordering::SeqCst);
            Ok(())
        },
        &mut |step| {
            if step == Step::OutputsPrepared {
                fs::write(root.join("keep.bin"), "External edit")?;
            }
            Ok(())
        },
    );
    assert!(
        result.is_err(),
        "changed live content must not become a successful no-op"
    );
    assert!(!recorded.load(Ordering::SeqCst));
    let backup = manager.list_backups().unwrap().pop().unwrap();
    assert_eq!(
        fs::read(backup.path.join("payload/keep.bin")).unwrap(),
        b"unrelated original"
    );
    assert_eq!(fs::read(root.join("keep.bin")).unwrap(), b"External edit");
}

fn empty_report() -> InjectionReport {
    InjectionReport {
        skip_reasons: Default::default(),
        files_modified: 0,
        strings_written: 0,
        strings_skipped: 0,
        warnings: vec![],
        files_written: vec![],
    }
}

#[test]
fn noop_retention_finalizer_runs_only_after_completion_under_game_lock() {
    let outer = fixture();
    let root = outer.path().join("game");
    let finalized = AtomicBool::new(false);
    run_with_backup(
        &root,
        "fixture",
        None,
        || Ok(()),
        |_, _, _| Ok(empty_report()),
        |_, _| Ok("recorded"),
        |_, _, recorded| {
            assert_eq!(*recorded, "recorded");
            assert!(GameLock::acquire(&root).is_err());
            assert!(matches!(
                load(&root.canonicalize()?)?.unwrap().phase,
                Phase::Completed
            ));
            finalized.store(true, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap();
    assert!(finalized.load(Ordering::SeqCst));
    assert!(GameLock::acquire(&root).is_ok());
}

#[test]
fn noop_retention_keeps_backup_for_created_directory_only_plan() {
    let outer = fixture();
    let root = outer.path().join("game");
    let manager = BackupManager::new(outer.path().join("backups"));
    let finalized = AtomicBool::new(false);
    let (backup, report, _) = run_with_backup(
        &root,
        "fixture",
        None,
        || manager.create_backup(&root),
        |work, _, _| {
            fs::create_dir(work.join("new-empty"))?;
            Ok(empty_report())
        },
        |_, _| Ok(()),
        |_, _, _| {
            finalized.store(true, Ordering::SeqCst);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(report.files_modified, 0);
    assert!(root.join("new-empty").is_dir());
    assert!(!finalized.load(Ordering::SeqCst));
    assert!(backup.path.join("manifest.json").is_file());
}

#[test]
fn noop_retention_skips_finalizer_on_record_failure_or_late_live_change() {
    for late_change in [false, true] {
        let outer = fixture();
        let root = outer.path().join("game");
        let manager = BackupManager::new(outer.path().join("backups"));
        let finalized = AtomicBool::new(false);
        let result = run_with_backup_hook(
            &root,
            "fixture",
            None,
            || manager.create_backup(&root),
            |_, _, _| Ok(empty_report()),
            (
                |_, _| {
                    if late_change {
                        Ok(())
                    } else {
                        Err(error("record failed"))
                    }
                },
                |_, _, _| {
                    finalized.store(true, Ordering::SeqCst);
                    Ok(())
                },
            ),
            &mut |step| {
                if late_change && step == Step::Recorded {
                    fs::write(root.join("keep.bin"), "Late external edit")?;
                }
                Ok(())
            },
        );
        assert!(result.is_err());
        assert!(!finalized.load(Ordering::SeqCst));
        let backup = manager.list_backups().unwrap().pop().unwrap();
        assert_eq!(
            fs::read(backup.path.join("payload/keep.bin")).unwrap(),
            b"unrelated original"
        );
    }
}

#[test]
fn reviewed_recovery_cannot_mutate_a_different_or_finished_operation() {
    let outer = fixture();
    let root = outer.path().join("game");
    let original = snapshot(&root);
    interrupted(&root, Step::FilesCommitted);
    let id = status(&root).unwrap().pending.unwrap().transaction_id;
    let before = snapshot(&root);
    let op = load(&root.canonicalize().unwrap()).unwrap().unwrap();
    let phase = fs::read(op.directory.join("phase.json")).unwrap();
    for force in [false, true] {
        let error = recover(
            &root,
            InjectionRecoveryOptions {
                force,
                expected_transaction_id: Some("stale-operation".into()),
            },
        )
        .unwrap_err();
        assert!(error.to_string().contains("operation changed"));
        assert_eq!(snapshot(&root), before);
        assert_eq!(fs::read(op.directory.join("phase.json")).unwrap(), phase);
    }
    recover(
        &root,
        InjectionRecoveryOptions {
            expected_transaction_id: Some(id.clone()),
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(snapshot(&root), original);
    assert!(recover(
        &root,
        InjectionRecoveryOptions {
            expected_transaction_id: Some(id),
            ..Default::default()
        }
    )
    .is_err());
    // Existing CLI callers without a reviewed ID remain idempotent.
    assert_eq!(recover(&root, Default::default()).unwrap().restored, 0);
}

#[test]
fn complete_inventory_installs_unreported_modified_added_and_empty_directories() {
    let outer = fixture();
    let root = outer.path().join("game");
    let (_, report, _) = run(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        plugin,
        |report| {
            assert!(GameLock::acquire(&root).is_err());
            assert_eq!(report.files_written.len(), 3);
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(report.files_modified, 3);
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"translated payload"
    );
    assert_eq!(
        fs::read(root.join("new/added.bin")).unwrap(),
        b"new translation"
    );
    assert!(root.join("empty").is_dir());
    assert_eq!(
        fs::read(root.join(".locust/sentinel")).unwrap(),
        b"patch metadata"
    );
    assert!(status(&root).unwrap().pending.is_none());
    let operation = load(&root.canonicalize().unwrap()).unwrap().unwrap();
    assert!(!operation.directory.join("work").exists());
    assert!(!operation.directory.join("results").exists());
    assert_eq!(
        fs::read(operation.directory.join("originals/0")).unwrap(),
        b"original payload"
    );
}

#[test]
fn every_interrupted_phase_recovers_exactly_and_repeated_recovery_is_idempotent() {
    for step in [
        Step::Preparing,
        Step::PlanPublished,
        Step::Installed(0),
        Step::Installed(2),
        Step::FilesCommitted,
        Step::Recorded,
    ] {
        let outer = fixture();
        let root = outer.path().join("game");
        let before = snapshot(&root);
        interrupted(&root, step);
        assert!(status(&root).unwrap().pending.is_some(), "{step:?}");
        assert!(ensure_no_pending(&root).is_err());
        let backup_called = AtomicBool::new(false);
        assert!(run(
            &root,
            "fixture",
            None,
            || {
                backup_called.store(true, Ordering::SeqCst);
                Ok(())
            },
            plugin,
            |_| Ok(())
        )
        .is_err());
        assert!(!backup_called.load(Ordering::SeqCst));
        recover(&root, Default::default()).unwrap();
        assert_eq!(snapshot(&root), before, "{step:?}");
        assert!(status(&root).unwrap().pending.is_none());
        assert_eq!(recover(&root, Default::default()).unwrap().restored, 0);
    }
}

#[test]
fn corruption_and_user_edits_veto_all_game_and_marker_changes_before_restore() {
    for kind in [
        "backup",
        "edited-added",
        "edited-replaced",
        "invalid-path",
        "wrong-root",
        "duplicate",
        "invalid-size",
    ] {
        let outer = fixture();
        let root = outer.path().join("game");
        interrupted(&root, Step::FilesCommitted);
        let op = load(&root.canonicalize().unwrap()).unwrap().unwrap();
        match kind {
            "backup" => fs::write(op.directory.join("originals/1"), b"bad").unwrap(),
            "edited-added" => fs::write(root.join("new/added.bin"), b"user translation").unwrap(),
            "edited-replaced" => fs::write(root.join("data/header.bin"), b"user header").unwrap(),
            _ => {
                let mut plan: Plan = read(&op.directory.join("plan.json")).unwrap();
                match kind {
                    "invalid-path" => plan.files[0].path = "../outside".into(),
                    "wrong-root" => plan.game_root = outer.path().to_owned(),
                    "duplicate" => plan.files.push(plan.files[0].clone()),
                    _ => plan.files[1].original.as_mut().unwrap().size += 1,
                }
                publish(&root, &op.directory.join("plan.json"), &plan).unwrap();
            }
        }
        let before = snapshot(&root);
        let phase = fs::read(op.directory.join("phase.json")).unwrap();
        assert!(recover(&root, Default::default()).is_err(), "{kind}");
        assert_eq!(snapshot(&root), before, "{kind}");
        assert_eq!(
            fs::read(op.directory.join("phase.json")).unwrap(),
            phase,
            "{kind}"
        );
    }
}

#[test]
fn force_preserves_all_conflicting_bytes_before_recovery_and_keeps_unrelated_files() {
    let outer = fixture();
    let root = outer.path().join("game");
    let original = snapshot(&root);
    interrupted(&root, Step::FilesCommitted);
    fs::write(root.join("data/header.bin"), b"edited header").unwrap();
    fs::write(root.join("new/added.bin"), b"edited translation").unwrap();
    let pending = status(&root).unwrap().pending.unwrap();
    assert_eq!(pending.conflicts.len(), 2);
    let report = recover(
        &root,
        InjectionRecoveryOptions {
            force: true,
            ..Default::default()
        },
    )
    .unwrap();
    assert_eq!(report.preserved_conflicts.len(), 2);
    let bytes: BTreeSet<_> = report
        .preserved_conflicts
        .iter()
        .map(|p| fs::read(p).unwrap())
        .collect();
    assert!(bytes.contains(b"edited header".as_slice()));
    assert!(bytes.contains(b"edited translation".as_slice()));
    assert_eq!(snapshot(&root), original);
}

#[test]
fn interrupted_recovery_and_missing_replaced_targets_are_safe_to_retry() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    interrupted(&root, Step::FilesCommitted);
    fs::remove_file(root.join("data/a.bin")).unwrap();
    assert!(recover_with_hook(
        &root,
        Default::default(),
        &mut |step| if step == Step::Restored(0) {
            Err(error("recovery interrupted"))
        } else {
            Ok(())
        }
    )
    .is_err());
    assert_eq!(
        status(&root).unwrap().pending.unwrap().phase,
        InjectionPhase::RollingBack
    );
    recover(&root, Default::default()).unwrap();
    assert_eq!(snapshot(&root), before);
}

#[test]
fn staging_errors_deletions_and_original_races_never_install_partial_output() {
    for case in [
        "plugin-error",
        "deleted-file",
        "raced-original",
        "raced-directory",
    ] {
        let outer = fixture();
        let root = outer.path().join("game");
        let mut before = snapshot(&root);
        let result = run(
            &root,
            "fixture",
            None,
            || Ok(()),
            |work, selected| {
                let report = plugin(work, selected)?;
                match case {
                    "plugin-error" => return Err(error("plugin failed after writes")),
                    "deleted-file" => fs::remove_file(work.join("keep.bin"))?,
                    "raced-original" => {
                        fs::write(root.join("data/header.bin"), b"external update")?
                    }
                    _ => fs::create_dir(root.join("new"))?,
                }
                Ok(report)
            },
            |_| Ok(()),
        );
        assert!(result.is_err(), "{case}");
        if case == "raced-original" {
            before.insert(
                PathBuf::from("data/header.bin"),
                b"external update".to_vec(),
            );
        }
        assert_eq!(snapshot(&root), before, "{case}");
        assert!(status(&root).unwrap().pending.is_none(), "{case}");
    }
}

#[test]
fn database_recording_failure_leaves_recoverable_committed_state() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let db = Database::open(&outer.path().join("project.db")).unwrap();
    let mut entry = StringEntry::new("line", "source", root.join("data/a.bin"));
    entry.translation = Some("translation".into());
    entry.status = crate::models::StringStatus::Translated;
    db.save_entries(&[entry]).unwrap();
    // Simulate termination/error after a real SQLite recording commit, before
    // the transaction's terminal marker can acknowledge it.
    let result = run(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        plugin,
        |report| {
            db.record_injection(Some("es"), &root, &report.files_written)?;
            Err::<(), _>(error("simulated failure after SQLite commit"))
        },
    );
    assert!(result.is_err());
    assert!(db.get_injection(Some("es")).unwrap().is_some());
    assert_eq!(
        status(&root).unwrap().pending.unwrap().phase,
        InjectionPhase::CommittedUnrecorded
    );
    recover(&root, Default::default()).unwrap();
    assert_eq!(snapshot(&root), before);
    // Recovery does not mutate SQLite or trust a database path from the journal.
    assert!(db.get_injection(Some("es")).unwrap().is_some());
    let packed = crate::patch::pack_injection_recording(
        &db,
        crate::patch::PackOptions {
            game: None,
            game_path: root,
            lang: Some("es".into()),
            output: outer.path().join("stale.zip"),
            pristine: None,
            engine: Some("fixture".into()),
            project: outer.path().join("project.db"),
            require_pristine: false,
        },
    )
    .unwrap_err();
    assert!(
        packed.to_string().contains("changed")
            || packed.to_string().contains("modified")
            || packed.to_string().contains("missing"),
        "{packed}"
    );
}

#[test]
fn new_private_plugin_scratch_is_not_installed_and_legacy_lookalikes_survive() {
    let outer = fixture();
    let root = outer.path().join("game");
    let old = format!(".locust-stage-{}", uuid::Uuid::new_v4());
    fs::create_dir(root.join(&old)).unwrap();
    fs::write(root.join(&old).join("sentinel"), b"legacy").unwrap();
    let mut fresh = PathBuf::new();
    run(
        &root,
        "fixture",
        None,
        || Ok(()),
        |work, selected| {
            let report = plugin(work, selected)?;
            use std::io::Write;
            let mut stage = crate::patch::stream::StagingDir::create_prepared(work)?;
            stage.create_file("previous")?.write_all(b"private")?;
            fresh = PathBuf::from(stage.path().file_name().unwrap());
            stage.disarm();
            Ok(report)
        },
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(
        fs::read(root.join(&old).join("sentinel")).unwrap(),
        b"legacy"
    );
    assert!(!root.join(&fresh).exists());
}

#[test]
fn unknown_store_and_game_lock_refuse_before_backup_or_plugin_writes() {
    let outer = fixture();
    let root = outer.path().join("game");
    let lock = GameLock::acquire(&root).unwrap();
    assert!(run(
        &root,
        "fixture",
        None,
        || -> Result<()> { panic!("backup under competing lock") },
        plugin,
        |_| Ok(())
    )
    .is_err());
    drop(lock);
    fs::create_dir(root.join(STORE_DIR)).unwrap();
    fs::write(root.join(STORE_DIR).join("sentinel"), b"user directory").unwrap();
    assert!(run(
        &root,
        "fixture",
        None,
        || -> Result<()> { panic!("backup over unknown metadata") },
        plugin,
        |_| Ok(())
    )
    .is_err());
    assert_eq!(
        fs::read(root.join(STORE_DIR).join("sentinel")).unwrap(),
        b"user directory"
    );
}

struct VirtualPlugin;
impl FormatPlugin for VirtualPlugin {
    fn id(&self) -> &str {
        "virtual-fixture"
    }
    fn name(&self) -> &str {
        self.id()
    }
    fn supported_extensions(&self) -> &[&str] {
        &["bundle"]
    }
    fn extract(&self, _: &Path) -> Result<Vec<StringEntry>> {
        unreachable!()
    }
    fn inject(&self, path: &Path, entries: &[StringEntry]) -> Result<InjectionReport> {
        let physical = path.join("game.bundle");
        assert_eq!(entries[0].file_path, physical.join("CAB-node"));
        assert_eq!(entries[0].metadata["resource"], "virtual/unchanged");
        fs::write(&physical, entries[0].translation.as_ref().unwrap())?;
        Ok(InjectionReport {
            skip_reasons: BTreeMap::new(),
            files_modified: 1,
            strings_written: 1,
            strings_skipped: 0,
            warnings: vec![],
            files_written: vec![physical],
        })
    }
    fn inject_add(
        &self,
        path: &Path,
        language: &str,
        entries: &[StringEntry],
    ) -> Result<InjectionReport> {
        let _lock = GameLock::acquire(path)?;
        assert_eq!(entries[0].file_path, path.join("game.bundle/CAB-node"));
        let dir = path.join("tl").join(language);
        fs::create_dir_all(&dir)?;
        let output = dir.join("translation.txt");
        fs::write(&output, entries[0].translation.as_ref().unwrap())?;
        Ok(InjectionReport {
            skip_reasons: BTreeMap::new(),
            files_modified: 1,
            strings_written: 1,
            strings_skipped: 0,
            warnings: vec![],
            files_written: vec![output],
        })
    }
}

#[test]
fn direct_integration_remaps_virtual_suffix_and_records_real_game_paths() {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("game");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("game.bundle"), "日本語").unwrap();
    let db = Database::open(&outer.path().join("project.db")).unwrap();
    let mut entry = StringEntry::new("virtual", "日本語", root.join("game.bundle/CAB-node"));
    entry.translation = Some("Translation".into());
    entry
        .metadata
        .insert("resource".into(), serde_json::json!("virtual/unchanged"));
    db.save_entries(&[entry]).unwrap();
    let mut registry = FormatRegistry::new();
    registry.register(Box::new(VirtualPlugin));
    let report = inject_direct(
        &registry,
        &db,
        &BackupManager::new(outer.path().join("backups")),
        &root,
        "virtual-fixture",
        &["es".into()],
    )
    .unwrap();
    assert_eq!(
        report.files_written,
        vec![display_path(
            &root.canonicalize().unwrap().join("game.bundle")
        )]
    );
    assert!(db.get_injection(Some("es")).unwrap().is_some());
    assert_eq!(fs::read(root.join("game.bundle")).unwrap(), b"Translation");
}

#[test]
fn selected_single_file_uses_parent_lock_and_does_not_clone_or_overwrite_siblings() {
    let outer = fixture();
    let root = outer.path().join("game");
    let selected = root.join("keep.bin");
    run(
        &selected,
        "single",
        None,
        || Ok(()),
        |work, copy| {
            assert_eq!(copy, work.join("keep.bin"));
            assert!(!work.join("data").exists());
            fs::write(copy, b"translated file")?;
            Ok(InjectionReport {
                skip_reasons: BTreeMap::new(),
                files_modified: 1,
                strings_written: 1,
                strings_skipped: 0,
                warnings: vec![],
                files_written: vec![copy.to_owned()],
            })
        },
        |_| Ok(()),
    )
    .unwrap();
    assert_eq!(
        status(&selected).unwrap().game_root,
        root.canonicalize().unwrap()
    );
    assert!(ensure_no_pending(&selected).is_ok());
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"original payload"
    );
}

#[test]
fn real_process_termination_at_transaction_boundaries_recovers_from_disk_only() {
    use std::{
        process::{Child, Command, Stdio},
        time::{Duration, Instant},
    };
    struct Worker(Child);
    impl Drop for Worker {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    for phase in [
        "store",
        "operation-created",
        "operation-prepared",
        "operation-published",
        "preparing",
        "planned",
        "installed0",
        "installed2",
        "committed",
        "recorded",
        "recover0",
    ] {
        let outer = fixture();
        let root = outer.path().join("game");
        let before = snapshot(&root);
        let ready = outer.path().join("ready");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args([
                "--exact",
                "injection_transaction::tests::crash_child",
                "--ignored",
            ])
            .env("LOCUST_TX_TEST_ROOT", &root)
            .env("LOCUST_TX_TEST_PHASE", phase)
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(0x0800_0000);
        }
        let mut worker = Worker(command.spawn().unwrap());
        let deadline = Instant::now() + Duration::from_secs(15);
        while !ready.exists() {
            assert!(
                worker.0.try_wait().unwrap().is_none(),
                "child ended before failpoint: {phase}"
            );
            assert!(
                Instant::now() < deadline,
                "child never reached failpoint: {phase}"
            );
            std::thread::sleep(Duration::from_millis(5));
        }
        assert!(worker.0.try_wait().unwrap().is_none());
        worker.0.kill().unwrap();
        assert!(!worker.0.wait().unwrap().success());
        if phase == "store" {
            assert!(!root.join(STORE_DIR).exists());
            for (relative, bytes) in &before {
                assert_eq!(&fs::read(root.join(relative)).unwrap(), bytes);
            }
            assert!(status(&root).unwrap().pending.is_none());
            assert!(ensure_no_pending(&root).is_ok());
            run(&root, "fixture", None, || Ok(()), plugin, |_| Ok(())).unwrap();
            continue;
        }
        if phase.starts_with("operation-") {
            assert!(status(&root).unwrap().pending.is_none(), "{phase}");
            assert!(game_status(&root).unwrap().injections.is_empty(), "{phase}");
            recover(&root, Default::default()).unwrap();
            assert_eq!(snapshot(&root), before, "{phase}");
            for entry in fs::read_dir(root.join(STORE_DIR).join("operations")).unwrap() {
                let entry = entry.unwrap();
                if uuid::Uuid::parse_str(&entry.file_name().to_string_lossy()).is_ok() {
                    assert!(entry.path().join("phase.json").is_file());
                    assert!(entry.path().join("identity.json").is_file());
                }
            }
            run(&root, "fixture", None, || Ok(()), plugin, |_| Ok(())).unwrap();
            assert_eq!(game_status(&root).unwrap().injections.len(), 1);
            continue;
        }
        assert!(status(&root).unwrap().pending.is_some(), "{phase}");
        recover(&root, Default::default()).unwrap();
        assert_eq!(snapshot(&root), before, "{phase}");
        assert!(status(&root).unwrap().pending.is_none());
        assert_eq!(recover(&root, Default::default()).unwrap().restored, 0);
        if phase == "recorded" {
            let db = Database::open(&outer.path().join("recording.db")).unwrap();
            assert!(db.get_injection(Some("es")).unwrap().is_some());
        }
    }
}

#[test]
#[ignore = "hidden subprocess entrypoint; parent kills it without running Rust destructors"]
fn crash_child() {
    let root = PathBuf::from(std::env::var_os("LOCUST_TX_TEST_ROOT").unwrap());
    let phase = std::env::var("LOCUST_TX_TEST_PHASE").unwrap();
    let pause = || -> Result<()> {
        fs::write(root.parent().unwrap().join("ready"), b"ready")?;
        loop {
            std::thread::park();
        }
    };
    if phase == "recover0" {
        interrupted(&root, Step::FilesCommitted);
        recover_with_hook(&root, Default::default(), &mut |step| {
            if step == Step::Restored(0) {
                pause()
            } else {
                Ok(())
            }
        })
        .unwrap();
    } else {
        let expected = match phase.as_str() {
            "store" => Step::StorePrepared,
            "operation-created" => Step::OperationCreated,
            "operation-prepared" => Step::OperationPrepared,
            "operation-published" => Step::OperationPublished,
            "preparing" => Step::Preparing,
            "planned" => Step::PlanPublished,
            "installed0" => Step::Installed(0),
            "installed2" => Step::Installed(2),
            "committed" => Step::FilesCommitted,
            "recorded" => Step::Recorded,
            _ => panic!("invalid child phase"),
        };
        let db = Database::open(&root.parent().unwrap().join("recording.db")).unwrap();
        run_with_hook(
            &root,
            "fixture",
            Some("es"),
            || Ok(()),
            plugin,
            |report| db.record_injection(Some("es"), &root, &report.files_written),
            &mut |step| if step == expected { pause() } else { Ok(()) },
        )
        .unwrap();
    }
}

#[test]
fn store_publication_failure_does_not_create_an_unrecoverable_namespace() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    assert!(run_with_hook(
        &root,
        "fixture",
        None,
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| if step == Step::StorePrepared {
            Err(error("before store publication"))
        } else {
            Ok(())
        }
    )
    .is_err());
    assert!(!root.join(STORE_DIR).exists());
    assert_eq!(snapshot(&root), before);
    assert!(status(&root).unwrap().pending.is_none());
    run(&root, "fixture", None, || Ok(()), plugin, |_| Ok(())).unwrap();
}

fn private_copies(directory: &Path) -> Vec<&'static str> {
    let names = ["work", "results", "originals"].into_iter();
    names.filter(|name| directory.join(name).exists()).collect()
}

fn newest_operation(root: &Path) -> PathBuf {
    load(&root.canonicalize().unwrap())
        .unwrap()
        .unwrap()
        .directory
}

#[test]
fn a_failed_injection_leaves_no_copies_of_the_game() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let result = run(
        &root,
        "fixture",
        None,
        || Ok(()),
        |work, selected| {
            plugin(work, selected)?;
            Err(error("the archive cannot be read"))
        },
        |_| Ok(()),
    );
    assert!(result.unwrap_err().to_string().contains("cannot be read"));
    assert_eq!(snapshot(&root), before);
    assert!(private_copies(&newest_operation(&root)).is_empty());

    // The game changed after the files were prepared.
    let changed = root.join("data/header.bin");
    let result = run_with_hook(
        &root,
        "fixture",
        None,
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| {
            if step == Step::OutputsPrepared {
                fs::write(&changed, b"another version")?;
            }
            Ok(())
        },
    );
    assert!(result.unwrap_err().to_string().contains("game changed"));
    assert!(private_copies(&newest_operation(&root)).is_empty());
}

/// As on a disk that is full of the copy: no new phase can be written beside it.
#[test]
fn an_injection_that_fails_on_a_full_disk_does_not_stay_unfinished() {
    let no_room = |root: &Path| {
        let root = root.to_path_buf();
        move |step| match step {
            Step::Aborting if newest_operation(&root).join("work").exists() => {
                Err(error("no space left"))
            }
            _ => Ok(()),
        }
    };
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let result = run_with_hook(
        &root,
        "fixture",
        None,
        || Ok(()),
        |_, _| Err(error("cannot write the archive")),
        |_| Ok(()),
        &mut no_room(&root),
    );
    let message = result.unwrap_err().to_string();
    assert!(message.contains("cannot write the archive"), "{message}");
    assert_eq!(snapshot(&root), before);
    assert!(status(&root).unwrap().pending.is_none());
    assert!(private_copies(&newest_operation(&root)).is_empty());

    // The same when the program was closed and the copy stayed.
    interrupted(&root, Step::Preparing);
    fs::create_dir_all(newest_operation(&root).join("work/data")).unwrap();
    let options = InjectionRecoveryOptions::default();
    recover_with_hook(&root, options, &mut no_room(&root)).unwrap();
    assert!(status(&root).unwrap().pending.is_none());
    assert!(private_copies(&newest_operation(&root)).is_empty());
}

#[test]
fn an_interrupted_copy_of_the_game_is_removed_without_following_links() {
    let outer = fixture();
    let root = outer.path().join("game");
    interrupted(&root, Step::Preparing);
    let directory = newest_operation(&root);
    fs::create_dir_all(directory.join("work/data")).unwrap();
    fs::write(directory.join("work/data/half.bin"), b"half of a file").unwrap();
    let locked = directory.join("work/data/locked.bin");
    fs::write(&locked, b"locked").unwrap();
    let mut permissions = fs::metadata(&locked).unwrap().permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&locked, permissions).unwrap();
    let foreign = outer.path().join("foreign");
    fs::create_dir(&foreign).unwrap();
    fs::write(foreign.join("kept.txt"), b"kept").unwrap();
    // Needs a permission on Windows.
    #[cfg(windows)]
    let _ = std::os::windows::fs::symlink_dir(&foreign, directory.join("work/link"));
    #[cfg(unix)]
    std::os::unix::fs::symlink(&foreign, directory.join("work/link")).unwrap();

    let report = recover(&root, Default::default()).unwrap();
    assert_eq!(report.messages.len(), 1, "{:?}", report.messages);
    assert!(private_copies(&directory).is_empty());
    assert_eq!(fs::read(foreign.join("kept.txt")).unwrap(), b"kept");
}

#[test]
fn an_injection_removes_the_copies_that_earlier_ones_left() {
    let outer = fixture();
    let root = outer.path().join("game");
    let inject = |text: &'static [u8]| {
        run(
            &root,
            "fixture",
            None,
            || Ok(()),
            |work, _| {
                fs::write(work.join("data/a.bin"), text)?;
                Ok(InjectionReport {
                    skip_reasons: BTreeMap::new(),
                    files_modified: 1,
                    strings_written: 1,
                    strings_skipped: 0,
                    warnings: vec![],
                    files_written: vec![],
                })
            },
            |_| Ok(()),
        )
        .unwrap();
        newest_operation(&root)
    };
    let completed = inject(b"first");
    fs::create_dir(completed.join("work")).unwrap();
    fs::write(completed.join("work/a.bin"), b"left by an older version").unwrap();
    // Another entry that cannot be cleaned does not matter.
    let damaged = completed.with_file_name(uuid::Uuid::nil().to_string());
    fs::create_dir(&damaged).unwrap();
    fs::write(damaged.join("phase.json"), b"?").unwrap();
    inject(b"second");
    // The originals of a completed injection can still be needed.
    assert_eq!(private_copies(&completed), ["originals"]);
}

#[test]
fn an_injection_reports_its_steps() {
    use crate::backup::progress::{track, Progress, Step as Shown};
    let outer = fixture();
    let root = outer.path().join("game");
    let progress = std::sync::Arc::new(Progress::default());
    let shown = || progress.now().map(|now| now.step);
    track(&progress, || {
        run(
            &root,
            "fixture",
            None,
            || {
                assert_eq!(shown(), None);
                Ok(())
            },
            |work, selected| {
                assert_eq!(shown(), Some(Shown::Write));
                plugin(work, selected)
            },
            |_| {
                let now = progress.now().unwrap();
                assert_eq!(now.step, Shown::Check);
                assert!(now.total > 0 && now.done > 0, "{now:?}");
                Ok(())
            },
        )
        .unwrap();
    });
    assert_eq!(shown(), None);
}

#[test]
fn only_replaced_outputs_of_locust_are_not_kept() {
    let outer = fixture();
    let root = outer.path().join("game");
    let inject = |text: &'static [u8]| {
        run(
            &root,
            "fixture",
            None,
            || Ok(()),
            |work, selected| {
                let report = plugin(work, selected)?;
                fs::write(work.join("data/a.bin"), text)?;
                Ok(report)
            },
            |_| Ok(()),
        )
        .unwrap();
        // The next one creates these again.
        fs::remove_dir_all(root.join("new")).unwrap();
        fs::remove_dir(root.join("empty")).unwrap();
        newest_operation(&root)
    };
    let kept = |directory: &Path| -> Vec<Vec<u8>> {
        let mut files: Vec<_> = fs::read_dir(directory.join("originals"))
            .unwrap()
            .map(|file| fs::read(file.unwrap().path()).unwrap())
            .collect();
        files.sort();
        files
    };
    let first = inject(b"first");
    let originals = kept(&first);
    assert!(originals.contains(&b"original payload".to_vec()));
    let second = inject(b"second");
    assert_eq!(kept(&second), [b"first"]);
    // The user changes the file between two injections.
    fs::write(root.join("data/a.bin"), b"my own edit").unwrap();
    let third = inject(b"third");
    assert_eq!(kept(&third), [b"my own edit"]);
    inject(b"fourth");
    assert_eq!(kept(&first), originals);
    assert!(kept(&second).is_empty());
    assert_eq!(kept(&third), [b"my own edit"]);
}

#[test]
fn a_changed_file_is_moved_out_of_the_working_copy() {
    let outer = fixture();
    let root = outer.path().join("game");
    run_with_hook(
        &root,
        "fixture",
        None,
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| {
            if step == Step::OutputsPrepared {
                let directory = newest_operation(&root);
                assert!(!directory.join("work/data/a.bin").exists());
                assert_eq!(
                    fs::read(directory.join("results/0")).unwrap(),
                    b"translated payload"
                );
            }
            Ok(())
        },
    )
    .unwrap();
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"translated payload"
    );
}

#[test]
fn unknown_new_staging_data_is_diagnosed_and_preserved_before_game_mutation() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let fresh = format!(".locust-stage-{}", uuid::Uuid::new_v4());
    let result = run(
        &root,
        "fixture",
        None,
        || Ok(()),
        |work, selected| {
            let report = plugin(work, selected)?;
            fs::create_dir(work.join(&fresh))?;
            fs::write(
                work.join(&fresh).join("unexpected"),
                b"do not silently omit",
            )?;
            Ok(report)
        },
        |_| Ok(()),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("untracked staging"));
    assert_eq!(snapshot(&root), before);
    let operation = load(&root.canonicalize().unwrap()).unwrap().unwrap();
    assert_eq!(
        fs::read(
            operation
                .directory
                .join("work")
                .join(fresh)
                .join("unexpected")
        )
        .unwrap(),
        b"do not silently omit"
    );
}

#[test]
fn staging_tracking_has_nested_error_unwind_and_identity_contracts() {
    use crate::patch::stream::{track_prepared_staging, StagingDir};
    let outer = tempfile::tempdir().unwrap();
    let (child, all) = track_prepared_staging(|| {
        let (paths, child) = track_prepared_staging(|| {
            let mut stage = StagingDir::create_prepared(outer.path()).unwrap();
            let mut file = stage.create_file("previous").unwrap();
            use std::io::Write;
            file.write_all(b"owned").unwrap();
            let paths = (stage.path().to_owned(), stage.child("previous"));
            stage.disarm();
            paths
        });
        assert!(child.owns_directory(&paths.0));
        assert!(child.owns_file(&paths.1));
        (paths, child)
    });
    let ((directory, file), child) = child;
    assert!(all.owns_directory(&directory));
    assert!(all.owns_file(&file));
    fs::rename(&file, directory.join("saved")).unwrap();
    fs::write(&file, b"owned").unwrap();
    assert!(!child.owns_file(&file));
    assert!(!all.owns_file(&file));
    let (_, error_scope) = track_prepared_staging(|| Err::<(), _>("ordinary error"));
    assert!(!error_scope.owns_file(&file));
    let panic = std::panic::catch_unwind(|| track_prepared_staging(|| panic!("tracked unwind")));
    assert!(panic.is_err());
    let (live_path, clean_scope) = track_prepared_staging(|| {
        let stage = StagingDir::create_prepared(outer.path()).unwrap();
        let path = stage.path().to_owned();
        stage.create_file("temporary").unwrap();
        path
    });
    assert!(
        !live_path.exists(),
        "tracking handles must not prevent normal guard cleanup"
    );
    assert!(!clean_scope.owns_file(&file));
}

#[test]
fn invalid_translation_controls_reject_direct_before_backup_or_dispatch() {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("game");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("game.bundle"), b"original").unwrap();
    let db = Database::open_in_memory().unwrap();
    let mut entry = StringEntry::new(
        "invalid-control",
        "Hello {name}",
        root.join("game.bundle/CAB-node"),
    );
    entry.translation = Some("Hola".into());
    db.save_entries(&[entry]).unwrap();
    let mut registry = FormatRegistry::new();
    registry.register(Box::new(VirtualPlugin));
    let backup = outer.path().join("backups");
    let error = inject_direct(
        &registry,
        &db,
        &BackupManager::new(backup.clone()),
        &root,
        "virtual-fixture",
        &["es".into()],
    )
    .unwrap_err();
    assert!(
        error.to_string().contains("control") || error.to_string().contains("placeholder"),
        "{error}"
    );
    assert!(!backup.exists());
    assert!(!root.join(STORE_DIR).exists());
    assert_eq!(fs::read(root.join("game.bundle")).unwrap(), b"original");
}

#[tokio::test]
async fn add_integration_records_inside_transaction_and_sqlite_rejection_is_recoverable() {
    for reject_recording in [false, true] {
        let outer = tempfile::tempdir().unwrap();
        let root = outer.path().join("game");
        fs::create_dir(&root).unwrap();
        fs::write(root.join("game.bundle"), b"original bundle").unwrap();
        let db_path = outer.path().join("project.db");
        let db = std::sync::Arc::new(Database::open(&db_path).unwrap());
        let mut entry =
            StringEntry::new("add-entry", "original", root.join("game.bundle/CAB-node"));
        entry.translation = Some("traducción".into());
        db.save_entries(&[entry]).unwrap();
        if reject_recording {
            rusqlite::Connection::open(&db_path).unwrap().execute_batch("CREATE TRIGGER reject_record BEFORE INSERT ON injected_files BEGIN SELECT RAISE(ABORT, 'test recording rejection'); END;").unwrap();
        }
        let mut registry = FormatRegistry::new();
        registry.register(Box::new(VirtualPlugin));
        let injector = crate::extraction::MultiLangInjector::new(
            std::sync::Arc::new(registry),
            db.clone(),
            std::sync::Arc::new(BackupManager::new(outer.path().join("backups"))),
        );
        let (sender, _receiver) = tokio::sync::mpsc::channel(20);
        let report = injector
            .inject(
                &root,
                "virtual-fixture",
                crate::models::OutputMode::Add,
                vec!["es".into()],
                None,
                sender,
            )
            .await
            .unwrap();
        assert_eq!(
            fs::read(root.join("game.bundle")).unwrap(),
            b"original bundle"
        );
        if reject_recording {
            assert_eq!(report.languages_failed.len(), 1);
            assert!(report.languages_processed.is_empty());
            assert!(db.get_injection(Some("es")).unwrap().is_none());
            assert_eq!(
                status(&root).unwrap().pending.unwrap().phase,
                InjectionPhase::CommittedUnrecorded
            );
            recover(&root, Default::default()).unwrap();
            assert!(!root.join("tl/es/translation.txt").exists());
        } else {
            assert_eq!(report.languages_processed, vec!["es"]);
            assert!(
                db.get_injection(Some("es")).unwrap().is_some(),
                "Add must record before returning, without relying on an external companion call"
            );
            assert_eq!(
                fs::read_to_string(root.join("tl/es/translation.txt")).unwrap(),
                "traducción"
            );
            assert!(status(&root).unwrap().pending.is_none());
            let recorded_before = db.get_injection(Some("es")).unwrap().unwrap();
            fs::write(
                root.join("tl/es/translation.txt"),
                b"external edit after transaction",
            )
            .unwrap();
            let outcomes = crate::extraction::record_multilang_injection(
                &db,
                &report,
                &["es".into()],
                &|_| "unused".into(),
            )
            .unwrap();
            assert_eq!(
                outcomes,
                vec![(
                    "es".into(),
                    crate::extraction::RecordOutcome::Recorded { files: 1 }
                )]
            );
            let recorded_after = db.get_injection(Some("es")).unwrap().unwrap();
            assert_eq!(
                serde_json::to_value(recorded_after).unwrap(),
                serde_json::to_value(recorded_before).unwrap(),
                "the Add companion must never rehash or rewrite a completed recording"
            );
        }
    }
}

#[test]
fn plugin_cannot_create_patch_metadata_or_overwrite_its_original_receipt() {
    let outer = fixture();
    let root = outer.path().join("game");
    fs::write(
        root.join(".locust/receipt.json"),
        serde_json::to_vec(&crate::patch::manifest::Receipt {
            schema_version: 1,
            patch_id: "installed".into(),
            patch_version: "1.0".into(),
            generator_version: "test".into(),
            language: "es".into(),
            engine: "fixture".into(),
            applied_at: "test".into(),
            verification: crate::patch::manifest::VerificationTier::Strict,
            forced: false,
            baseline: crate::patch::manifest::BackupBaseline::Pristine,
            created_dirs: vec![],
            replaced: vec![],
            added: vec![],
        })
        .unwrap(),
    )
    .unwrap();
    let before = snapshot(&root);
    let result = run(
        &root,
        "fixture",
        None,
        || Ok(()),
        |work, selected| {
            let report = plugin(work, selected)?;
            fs::create_dir(work.join(".locust"))?;
            fs::write(work.join(".locust/receipt.json"), b"forged")?;
            Ok(report)
        },
        |_| Ok(()),
    );
    assert!(result.is_err());
    assert_eq!(snapshot(&root), before);
}

#[test]
fn linked_recovery_destination_and_untracked_worker_thread_staging_fail_safely() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let result = run(
        &root,
        "fixture",
        None,
        || Ok(()),
        |work, selected| {
            let report = plugin(work, selected)?;
            let path = work.to_owned();
            std::thread::spawn(move || {
                use std::io::Write;
                let mut stage = crate::patch::stream::StagingDir::create_prepared(&path).unwrap();
                stage
                    .create_file("previous")
                    .unwrap()
                    .write_all(b"untracked worker")
                    .unwrap();
                stage.disarm();
            })
            .join()
            .unwrap();
            Ok(report)
        },
        |_| Ok(()),
    );
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("untracked staging"));
    assert_eq!(snapshot(&root), before);
    interrupted(&root, Step::FilesCommitted);
    let foreign = outer.path().join("foreign");
    fs::write(&foreign, b"foreign").unwrap();
    let changed = root.join("data/header.bin");
    fs::remove_file(&changed).unwrap();
    #[cfg(windows)]
    let linked = std::os::windows::fs::symlink_file(&foreign, &changed);
    #[cfg(unix)]
    let linked = std::os::unix::fs::symlink(&foreign, &changed);
    #[cfg(not(any(windows, unix)))]
    let linked: std::io::Result<()> = Err(std::io::ErrorKind::PermissionDenied.into());
    if let Err(error) = linked {
        assert_eq!(error.kind(), std::io::ErrorKind::PermissionDenied);
        return;
    }
    assert!(recover(
        &root,
        InjectionRecoveryOptions {
            force: true,
            ..Default::default()
        }
    )
    .is_err());
    assert_eq!(fs::read(foreign).unwrap(), b"foreign");
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"translated payload"
    );
}

#[test]
fn recovery_race_after_snapshot_never_adopts_unrecognized_bytes() {
    for force in [false, true] {
        let outer = fixture();
        let root = outer.path().join("game");
        interrupted(&root, Step::FilesCommitted);
        let operation = load(&root.canonicalize().unwrap()).unwrap().unwrap();
        let phase_before = fs::read(operation.directory.join("phase.json")).unwrap();
        let error = recover_with_hook(
            &root,
            InjectionRecoveryOptions {
                force,
                ..Default::default()
            },
            &mut |step| {
                if step == Step::RecoverySnapshot {
                    fs::write(root.join("new/added.bin"), b"late external edit")?;
                }
                Ok(())
            },
        )
        .unwrap_err();
        assert!(error
            .to_string()
            .contains("changed during recovery preflight"));
        assert_eq!(
            fs::read(root.join("new/added.bin")).unwrap(),
            b"late external edit"
        );
        assert_eq!(
            fs::read(root.join("data/a.bin")).unwrap(),
            b"translated payload"
        );
        assert_eq!(
            fs::read(operation.directory.join("phase.json")).unwrap(),
            phase_before
        );
    }
}

#[test]
fn later_readonly_target_vetoes_install_and_restore_before_earlier_files() {
    let outer = fixture();
    let root = outer.path().join("game");
    let later = root.join("data/header.bin");
    let original_permissions = fs::metadata(&later).unwrap().permissions();
    let mut readonly = original_permissions.clone();
    readonly.set_readonly(true);
    assert!(run_with_hook(
        &root,
        "fixture",
        None,
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| {
            if step == Step::OutputsPrepared {
                fs::set_permissions(&later, readonly.clone())?;
            }
            Ok(())
        }
    )
    .is_err());
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"original payload"
    );
    fs::set_permissions(&later, original_permissions.clone()).unwrap();
    interrupted(&root, Step::FilesCommitted);
    fs::set_permissions(&later, readonly).unwrap();
    let operation = load(&root.canonicalize().unwrap()).unwrap().unwrap();
    let phase = fs::read(operation.directory.join("phase.json")).unwrap();
    assert!(recover(
        &root,
        InjectionRecoveryOptions {
            force: true,
            ..Default::default()
        }
    )
    .is_err());
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"translated payload"
    );
    assert_eq!(
        fs::read(operation.directory.join("phase.json")).unwrap(),
        phase
    );
    fs::set_permissions(&later, original_permissions).unwrap();
    recover(&root, Default::default()).unwrap();
}

#[test]
fn display_path_strips_only_verbatim_prefixes() {
    #[cfg(windows)]
    {
        assert_eq!(display_path(Path::new(r"\\?\C:\x")), PathBuf::from(r"C:\x"));
        assert_eq!(
            display_path(Path::new(r"\\?\UNC\server\share\x")),
            PathBuf::from(r"\\server\share\x")
        );
        assert_eq!(display_path(Path::new(r"C:\x")), PathBuf::from(r"C:\x"));
    }
    assert_eq!(display_path(Path::new("rel/a")), PathBuf::from("rel/a"));
}

#[cfg(windows)]
#[test]
fn injection_report_omits_verbatim_windows_prefixes() {
    let outer = fixture();
    let root = outer.path().join("game");
    let (_, report, _) = run(&root, "fixture", Some("es"), || Ok(()), plugin, |_| Ok(())).unwrap();
    assert!(
        !report.files_written.is_empty(),
        "fixture plugin must report written files"
    );
    for path in &report.files_written {
        let text = path.to_string_lossy();
        assert!(
            !text.starts_with(r"\\?\"),
            "files_written must not be a verbatim path: {text}"
        );
    }
    for warning in &report.warnings {
        assert!(
            !warning.starts_with(r"\\?\"),
            "warning must not be a verbatim path: {warning}"
        );
        // The completion notice puts the originals directory after "retained at ",
        // so the warning string itself does not start with the prefix.
        assert!(
            !warning.contains(r"\\?\"),
            "warning must not embed a verbatim path: {warning}"
        );
    }
}

#[cfg(unix)]
#[test]
fn executable_permission_bits_survive_install_and_recovery() {
    use std::os::unix::fs::PermissionsExt;
    let outer = fixture();
    let root = outer.path().join("game");
    let target = root.join("data/a.bin");
    fs::set_permissions(&target, fs::Permissions::from_mode(0o755)).unwrap();
    interrupted(&root, Step::FilesCommitted);
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o755
    );
    recover(&root, Default::default()).unwrap();
    assert_eq!(
        fs::metadata(&target).unwrap().permissions().mode() & 0o7777,
        0o755
    );
}

// Cycle 139: real Direct/Add transactions, queried through the existing status API.
fn badge_fixture() -> (
    tempfile::TempDir,
    PathBuf,
    std::sync::Arc<Database>,
    std::sync::Arc<FormatRegistry>,
    std::sync::Arc<BackupManager>,
) {
    let outer = tempfile::tempdir().unwrap();
    let root = outer.path().join("game");
    fs::create_dir(&root).unwrap();
    fs::write(root.join("game.bundle"), "original").unwrap();
    let db = std::sync::Arc::new(Database::open(&outer.path().join("project.db")).unwrap());
    let mut entry = StringEntry::new("badge", "original", root.join("game.bundle/CAB-node"));
    entry.translation = Some("Translation".into());
    entry
        .metadata
        .insert("resource".into(), serde_json::json!("virtual/unchanged"));
    db.save_entries(&[entry]).unwrap();
    let mut registry = FormatRegistry::new();
    registry.register(Box::new(VirtualPlugin));
    let manager = std::sync::Arc::new(BackupManager::new(outer.path().join("backups")));
    (outer, root, db, std::sync::Arc::new(registry), manager)
}

fn badge_status(root: &Path) -> serde_json::Value {
    serde_json::to_value(status(root).unwrap()).unwrap()
}

#[test]
fn c139_status_clean_folder() {
    let (_outer, root, _, _, _) = badge_fixture();
    assert_eq!(badge_status(&root)["applied"], serde_json::json!([]));
    assert!(matches!(
        PatchStore::new(root).status().unwrap(),
        crate::patch::PatchStatus::NotPatched
    ));
}

#[test]
fn c139_status_direct_and_backup_restore() {
    let (_outer, root, db, registry, manager) = badge_fixture();
    let report = inject_direct(
        &registry,
        &db,
        &manager,
        &root,
        "virtual-fixture",
        &["es".into()],
    )
    .unwrap();
    let before = badge_status(&root);
    assert_eq!(before["applied"][0]["mode"], "direct");
    assert_eq!(before["applied"][0]["language"], "es");
    assert!(before["applied"][0]["applied_at"].is_string());
    manager.preview_restore(&report.backup_id).unwrap();
    assert_eq!(badge_status(&root), before, "preview is read-only");
    manager.restore(&report.backup_id).unwrap();
    assert_eq!(badge_status(&root)["applied"], serde_json::json!([]));
    assert_eq!(
        fs::read_to_string(root.join("game.bundle")).unwrap(),
        "original"
    );
}

#[tokio::test]
async fn c139_status_add_and_backup_restore() {
    let (_outer, root, db, registry, manager) = badge_fixture();
    let injector = crate::extraction::MultiLangInjector::new(registry, db, manager.clone());
    let (sender, _receiver) = tokio::sync::mpsc::channel(20);
    let report = injector
        .inject(
            &root,
            "virtual-fixture",
            crate::models::OutputMode::Add,
            vec!["fr".into()],
            None,
            sender,
        )
        .await
        .unwrap();
    assert!(report.languages_failed.is_empty());
    let applied = badge_status(&root)["applied"].clone();
    assert_eq!(applied[0]["mode"], "add");
    assert_eq!(applied[0]["language"], "fr");
    manager.restore(&report.backup_id).unwrap();
    assert_eq!(badge_status(&root)["applied"], serde_json::json!([]));
    assert!(!root.join("tl/fr/translation.txt").exists());
}

#[test]
fn c139_status_recovery_excludes_rolled_back_generation() {
    let outer = fixture();
    let root = outer.path().join("game");
    interrupted(&root, Step::FilesCommitted);
    let before = badge_status(&root);
    assert_eq!(before["applied"], serde_json::json!([]));
    assert_eq!(before["pending"]["phase"], "committed_unrecorded");
    recover(&root, Default::default()).unwrap();
    let after = badge_status(&root);
    assert_eq!(after["applied"], serde_json::json!([]));
    assert!(after["pending"].is_null());
}

#[test]
fn c139_status_zip_and_injection_coexist() {
    let (_outer, root, db, registry, manager) = badge_fixture();
    let receipt = crate::patch::Receipt {
        schema_version: 1,
        patch_id: "zip".into(),
        patch_version: "1".into(),
        generator_version: "test".into(),
        language: "de".into(),
        engine: "fixture".into(),
        applied_at: "2026-10-06T00:00:00Z".into(),
        verification: crate::patch::manifest::VerificationTier::Strict,
        forced: false,
        baseline: crate::patch::BackupBaseline::Pristine,
        created_dirs: vec![],
        replaced: vec![],
        added: vec![],
    };
    PatchStore::new(&root).write_receipt(&receipt).unwrap();
    inject_direct(
        &registry,
        &db,
        &manager,
        &root,
        "virtual-fixture",
        &["es".into()],
    )
    .unwrap();
    assert_eq!(
        PatchStore::new(&root).status().unwrap(),
        crate::patch::PatchStatus::Patched(receipt)
    );
    assert_eq!(badge_status(&root)["applied"][0]["language"], "es");
}

#[test]
fn c139_status_history_supersession_and_restore_boundary() {
    let outer = fixture();
    let root = outer.path().join("game");
    let manager = BackupManager::new(outer.path().join("backups"));
    let inject = |lang: &str| {
        run(
            &root,
            "fixture",
            Some(lang),
            || manager.create_backup(&root),
            |work, _| {
                fs::write(work.join("keep.bin"), lang)?;
                Ok(empty_report())
            },
            |_| Ok(()),
        )
        .unwrap()
        .0
    };
    let first = inject("es");
    let second = inject("fr");
    let after = badge_status(&root);
    assert_eq!(after["applied"].as_array().unwrap().len(), 1);
    assert_eq!(after["applied"][0]["language"], "fr");
    manager.restore(&second.id).unwrap();
    assert_eq!(badge_status(&root)["applied"][0]["language"], "es");
    manager.restore(&first.id).unwrap();
    assert_eq!(badge_status(&root)["applied"], serde_json::json!([]));
}

#[test]
fn c139_status_partial_restore_keeps_injection_and_single_file_scope() {
    let outer = fixture();
    let root = outer.path().join("game");
    let manager = BackupManager::new(outer.path().join("backups"));
    let selected = root.join("keep.bin");
    let backup = manager.create_backup(&selected).unwrap();
    run(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        |work, _| {
            fs::write(work.join("keep.bin"), "translated")?;
            fs::write(work.join("added.bin"), "added")?;
            Ok(empty_report())
        },
        |_| Ok(()),
    )
    .unwrap();
    manager.restore(&backup.id).unwrap();
    assert_eq!(badge_status(&root)["applied"][0]["changed_files"], 1);
    assert_eq!(fs::read(selected).unwrap(), b"unrelated original");
    assert_eq!(fs::read(root.join("added.bin")).unwrap(), b"added");
}

#[tokio::test]
async fn c139_status_restoring_backup_keeps_edited_add_evidence() {
    let (_outer, root, db, registry, manager) = badge_fixture();
    let injector = crate::extraction::MultiLangInjector::new(registry, db, manager.clone());
    let (sender, _receiver) = tokio::sync::mpsc::channel(20);
    let report = injector
        .inject(
            &root,
            "virtual-fixture",
            crate::models::OutputMode::Add,
            vec!["es".into()],
            None,
            sender,
        )
        .await
        .unwrap();
    fs::write(
        root.join("tl/es/translation.txt"),
        "user edited translation",
    )
    .unwrap();
    manager.restore(&report.backup_id).unwrap();
    assert_eq!(badge_status(&root)["applied"][0]["mode"], "add");
}

#[test]
fn c139_status_legacy_mode_is_unknown_without_identity_and_time_is_optional() {
    let (_outer, root, db, registry, manager) = badge_fixture();
    inject_direct(
        &registry,
        &db,
        &manager,
        &root,
        "virtual-fixture",
        &["es".into()],
    )
    .unwrap();
    let operation = load(&root.canonicalize().unwrap()).unwrap().unwrap();
    fs::remove_file(operation.directory.join("identity.json")).unwrap();
    fs::remove_file(operation.directory.join("applied-at.json")).unwrap();
    let active_path = root.join(STORE_DIR).join("active.json");
    let mut active: serde_json::Value = read(&active_path).unwrap();
    active.as_object_mut().unwrap().remove("mode");
    fs::write(active_path, serde_json::to_vec(&active).unwrap()).unwrap();
    let plan_path = operation.directory.join("plan.json");
    let mut plan: serde_json::Value = read(&plan_path).unwrap();
    plan.as_object_mut().unwrap().remove("prepared_at");
    fs::write(plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
    let applied = badge_status(&root)["applied"].clone();
    assert_eq!(applied.as_array().unwrap().len(), 1);
    assert!(
        applied[0]["mode"].is_null(),
        "legacy records cannot prove the selected mode"
    );
    assert!(applied[0]["applied_at"].is_null());
    assert_eq!(applied[0]["language"], "es");
}

#[test]
fn c139_status_restore_replay_reactivates_translation_in_a_later_backup() {
    let outer = fixture();
    let root = outer.path().join("game");
    let manager = BackupManager::new(outer.path().join("backups"));
    let inject = |lang: &str| {
        run(
            &root,
            "fixture",
            Some(lang),
            || manager.create_backup(&root),
            |work, _| {
                fs::write(work.join("keep.bin"), lang)?;
                Ok(empty_report())
            },
            |_| Ok(()),
        )
        .unwrap()
        .0
    };
    let first = inject("es");
    let later = inject("fr");
    manager.restore(&first.id).unwrap();
    assert_eq!(badge_status(&root)["applied"], serde_json::json!([]));
    manager.restore(&later.id).unwrap();
    assert_eq!(fs::read(root.join("keep.bin")).unwrap(), b"es");
    assert_eq!(
        badge_status(&root)["applied"][0]["language"],
        "es",
        "restoring a translated backup must not claim original game"
    );
}

#[test]
fn c139_status_restore_undated_generation_uses_recorded_backup_hashes() {
    let (_outer, root, db, registry, manager) = badge_fixture();
    let report = inject_direct(
        &registry,
        &db,
        &manager,
        &root,
        "virtual-fixture",
        &["es".into()],
    )
    .unwrap();
    let operation = load(&root.canonicalize().unwrap()).unwrap().unwrap();
    let plan_path = operation.directory.join("plan.json");
    let mut plan: serde_json::Value = read(&plan_path).unwrap();
    plan.as_object_mut().unwrap().remove("prepared_at");
    fs::write(plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
    manager.restore(&report.backup_id).unwrap();
    assert_eq!(badge_status(&root)["applied"], serde_json::json!([]));
}

/// Keep `path` open for a moment, as an antivirus does with a new file.
#[cfg(windows)]
pub(super) fn hold_for_a_moment(path: &Path) {
    use std::os::windows::fs::OpenOptionsExt;
    let held = fs::OpenOptions::new()
        .read(true)
        .share_mode(1 | 2) // no FILE_SHARE_DELETE
        .open(path)
        .unwrap();
    std::thread::spawn(move || {
        std::thread::sleep(std::time::Duration::from_millis(100));
        drop(held);
    });
}

#[cfg(windows)]
#[test]
fn a_game_file_held_for_a_moment_is_still_injected_and_recovered() {
    let outer = fixture();
    let root = outer.path().join("game");
    let result = run_with_hook(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| match step {
            Step::PlanPublished => {
                hold_for_a_moment(&root.join("data/a.bin"));
                Ok(())
            }
            Step::FilesCommitted => Err(error("injected interruption")),
            _ => Ok(()),
        },
    );
    assert!(result.is_err());
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"translated payload",
        "{:?}",
        result.err()
    );
    recover_with_hook(&root, Default::default(), &mut |step| {
        if step == Step::RecoverySnapshot {
            hold_for_a_moment(&root.join("data/a.bin"));
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(
        fs::read(root.join("data/a.bin")).unwrap(),
        b"original payload"
    );
}

#[cfg(windows)]
#[test]
fn an_edit_saved_while_the_file_is_held_is_not_overwritten() {
    use std::{io::Write, os::windows::fs::OpenOptionsExt};
    let outer = fixture();
    let root = outer.path().join("game");
    let target = root.join("data/a.bin");
    let result = run_with_hook(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| {
            if step == Step::PlanPublished {
                let mut editor = fs::OpenOptions::new()
                    .write(true)
                    .share_mode(1 | 2) // no FILE_SHARE_DELETE
                    .open(&target)
                    .unwrap();
                std::thread::spawn(move || {
                    std::thread::sleep(std::time::Duration::from_millis(100));
                    editor.write_all(b"edited by a person").unwrap();
                });
            }
            Ok(())
        },
    );
    let message = result.expect_err("the edit must stop the injection");
    assert!(message.to_string().contains("changed"), "{message}");
    assert_eq!(fs::read(&target).unwrap(), b"edited by a person");
}

#[test]
fn a_moved_store_is_valid_until_one_record_names_another_path() {
    let outer = fixture();
    let root = outer.path().join("game");
    run(&root, "fixture", Some("es"), || Ok(()), plugin, |_| Ok(())).unwrap();
    let moved = outer.path().join("moved");
    fs::rename(&root, &moved).unwrap();
    assert!(validate_store(&moved).unwrap());
    assert_eq!(
        store_root(&moved).unwrap(),
        read::<StoreMarker>(&moved.join(STORE_DIR).join("store.json"))
            .map(|marker| Some(marker.game_root))
            .unwrap()
    );
    let before = status(&moved).unwrap();
    assert_eq!(before.applied.len(), 1);
    assert_eq!(before.game_root, moved.canonicalize().unwrap());

    let id = &before.applied[0].transaction_id;
    let path = moved
        .join(STORE_DIR)
        .join("operations")
        .join(id)
        .join("plan.json");
    let mut plan: Plan = read(&path).unwrap();
    plan.game_root = moved.canonicalize().unwrap();
    fs::write(&path, serde_json::to_vec(&plan).unwrap()).unwrap();
    assert!(status(&moved).is_err(), "records must agree with the store");
}

/// A game that was injected on one system and copied to a computer with another.
#[test]
fn a_store_from_another_system_stays_usable() {
    for foreign in [r"C:\Games\X", r"\\server\games\X", "/home/player/X"] {
        let outer = fixture();
        let root = outer.path().join("game");
        run(&root, "fixture", Some("es"), || Ok(()), plugin, |_| Ok(())).unwrap();
        for file in walkdir::WalkDir::new(root.join(STORE_DIR)) {
            let file = file.unwrap();
            if file.path().extension().is_none_or(|kind| kind != "json") {
                continue;
            }
            let mut record: serde_json::Value =
                serde_json::from_slice(&fs::read(file.path()).unwrap()).unwrap();
            if let Some(recorded) = record.get_mut("game_root") {
                *recorded = foreign.into();
                fs::write(file.path(), serde_json::to_vec(&record).unwrap()).unwrap();
            }
        }
        assert_eq!(store_root(&root).unwrap(), Some(PathBuf::from(foreign)));
        assert_eq!(status(&root).unwrap().applied.len(), 1, "{foreign}");
        let again = |work: &Path, _: &Path| {
            fs::write(work.join("data/a.bin"), b"second translation")?;
            Ok(InjectionReport {
                skip_reasons: BTreeMap::new(),
                files_modified: 1,
                strings_written: 1,
                strings_skipped: 0,
                warnings: vec![],
                files_written: vec![],
            })
        };
        run(&root, "fixture", Some("es"), || Ok(()), again, |_| Ok(())).unwrap();
        assert_eq!(status(&root).unwrap().applied.len(), 2, "{foreign}");
    }
}

/// Windows writes undone files in lower case and without a Unix mode.
#[test]
fn undone_files_and_modes_from_another_system_are_understood() {
    let known = |names: &[&str]| -> BTreeSet<PathBuf> {
        names
            .iter()
            .map(|name| output_key(Path::new(name)))
            .collect()
    };
    let one = known(&["www/data/Map001.json", "www/data/Map002.json"]);
    for written in ["www/data/map001.json", "www/data/Map001.json"] {
        assert_eq!(
            this_system_key(Path::new(written), &one),
            Some(output_key(Path::new("www/data/Map001.json")))
        );
    }
    assert_eq!(
        this_system_key(Path::new("www/data/map003.json"), &one),
        None
    );
    #[cfg(target_os = "linux")]
    assert_eq!(
        this_system_key(Path::new("A.JSON"), &known(&["a.json", "A.json"])),
        None
    );

    let file = |unix_mode| Fingerprint {
        sha256: "a".into(),
        size: 1,
        readonly: unix_mode == Some(0o444),
        unix_mode,
    };
    assert_eq!(file(None), file(Some(0o444)));
    assert_ne!(file(Some(0o444)), file(Some(0o644)));
    assert_eq!(file(None), file(Some(0o644)));
    assert_eq!(file(Some(0o644)), file(Some(0o644)));
    assert_ne!(file(Some(0o755)), file(Some(0o644)));
}

#[test]
fn a_store_that_another_system_undid_stays_usable() {
    let outer = fixture();
    let root = outer.path().join("game");
    fs::write(root.join("data/Map001.json"), b"[]").unwrap();
    let translate = |work: &Path, _: &Path| {
        fs::write(work.join("data/Map001.json"), b"[1]")?;
        Ok(InjectionReport {
            skip_reasons: BTreeMap::new(),
            files_modified: 1,
            strings_written: 1,
            strings_skipped: 0,
            warnings: vec![],
            files_written: vec![],
        })
    };
    run(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        translate,
        |_| Ok(()),
    )
    .unwrap();
    let id = status(&root).unwrap().applied[0].transaction_id.clone();
    let operation = root.join(STORE_DIR).join("operations").join(id);
    for written in ["data/map001.json", "data/Map001.json"] {
        let paths = serde_json::to_vec(&[written]).unwrap();
        fs::write(operation.join("restored.json"), paths).unwrap();
        let lock = GameLock::acquire(&root).unwrap();
        let generations = committed_generations(lock.root()).unwrap();
        let key = output_key(Path::new("data/Map001.json"));
        assert_eq!(generations[0].restored, BTreeSet::from([key]));
    }
}

#[test]
fn rows_of_a_project_from_another_system_follow_the_game() {
    let here = tempfile::tempdir().unwrap();
    for (old, file) in [
        (r"C:\Games\X", r"C:\Games\X\www\Map001.json"),
        (r"\\?\C:\Games\X", r"c:\games\x\www\Map001.json"),
        ("/home/player/X", "/home/player/X/www/Map001.json"),
    ] {
        let db = crate::database::Database::open_in_memory().unwrap();
        let outside = PathBuf::from(format!("{old}2/Map001.json"));
        db.save_entries(&[
            crate::models::StringEntry::new("in", "Hi", PathBuf::from(file)),
            crate::models::StringEntry::new("out", "Hi", outside.clone()),
        ])
        .unwrap();
        assert!(crate::database::is_absolute_anywhere(Path::new(old)));
        db.relocate_game(Path::new(old), here.path()).unwrap();
        let path = |id: &str| db.get_entry(id).unwrap().unwrap().file_path;
        assert_eq!(path("in"), here.path().join("www").join("Map001.json"));
        assert_eq!(path("out"), outside);
    }
}

/// Nothing is installed yet when the plan is checked, so a refused plan does not
/// need a recovery.
#[test]
fn a_plan_that_is_refused_before_installing_leaves_nothing_pending() {
    let outer = fixture();
    let root = outer.path().join("game");
    let before = snapshot(&root);
    let result = run_with_hook(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |step| {
            if step == Step::OutputsPrepared {
                // The saved original does not match the plan any more.
                for file in walkdir::WalkDir::new(root.join(STORE_DIR)) {
                    let file = file.unwrap();
                    let folder = file.path().parent().unwrap();
                    if folder.ends_with("originals") {
                        fs::write(file.path(), b"damaged")?;
                    }
                }
            }
            Ok(())
        },
    );
    let message = result.unwrap_err().to_string();
    assert!(message.contains("backup hash/size mismatch"), "{message}");
    assert_eq!(snapshot(&root), before);
    ensure_no_pending(&root).unwrap();
    run_with_hook(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        plugin,
        |_| Ok(()),
        &mut |_| Ok(()),
    )
    .unwrap();
}

/// `Story.rpy` and `story.rpy` are two files on Linux.
#[cfg(target_os = "linux")]
#[test]
fn files_that_differ_only_in_case_are_injected_on_linux() {
    let outer = fixture();
    let root = outer.path().join("game");
    run_with_hook(
        &root,
        "fixture",
        Some("es"),
        || Ok(()),
        |work, selected| {
            fs::write(work.join("data/Story.rpy"), b"upper")?;
            fs::write(work.join("data/story.rpy"), b"lower")?;
            plugin(work, selected)
        },
        |_| Ok(()),
        &mut |_| Ok(()),
    )
    .unwrap();
    assert_eq!(fs::read(root.join("data/Story.rpy")).unwrap(), b"upper");
    assert_eq!(fs::read(root.join("data/story.rpy")).unwrap(), b"lower");
    ensure_no_pending(&root).unwrap();
}

#[test]
fn a_cancelled_injection_leaves_the_game_and_no_copy_of_it() {
    use crate::backup::progress::{track_cancellable, Progress};
    let progress = std::sync::Arc::new(Progress::default());
    // Cancelled before the copy, and while the translation is written.
    for early in [true, false] {
        let outer = fixture();
        let root = outer.path().join("game");
        let before = inventory(&root, &root, true).unwrap();
        let result = track_cancellable(&progress, || {
            run(
                &root,
                "fixture",
                None,
                || {
                    if early {
                        assert!(progress.cancel());
                    }
                    Ok(())
                },
                |work, selected| {
                    assert!(!early, "nothing is written after a cancel");
                    assert!(progress.cancel());
                    plugin(work, selected)
                },
                |_| -> Result<()> { unreachable!("a cancelled injection is not recorded") },
            )
        });
        assert!(
            matches!(result, Err(LocustError::InjectionCancelled)),
            "early: {early}"
        );
        assert_eq!(inventory(&root, &root, true).unwrap(), before);
        ensure_no_pending(&root).unwrap();
        if !early {
            assert!(private_copies(&newest_operation(&root)).is_empty());
        }
        // The next one starts as if nothing had happened.
        run(&root, "fixture", None, || Ok(()), plugin, |_| Ok(())).unwrap();
    }
}
