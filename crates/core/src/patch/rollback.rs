//! Rollback to the pristine (or pre-apply) state using RULE R1.

use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};

use crate::database::sha256_path;
use crate::error::{LocustError, Result};

use super::manifest::{
    BackupBaseline, BackupManifest, JournalState, ReceiptAdded, ReceiptReplaced,
};
use super::store::{PatchStatus, PatchStore};
use super::zipsec::{case_fold_key, safe_stored_rel};

#[derive(Debug, Clone, Default)]
pub struct RollbackOptions {
    /// When true, delete user-edited added files, and put the originals over replaced
    /// files that changed later, without aborting for confirmation.
    pub delete_modified_added: bool,
}

#[derive(Debug, Clone)]
pub struct RollbackReport {
    pub restored: usize,
    pub deleted: usize,
    pub baseline: Option<BackupBaseline>,
    pub messages: Vec<String>,
    /// Added files that looked user-edited (receipt path) and were kept because
    /// confirmation was required and not given.
    pub aborted_edited: Vec<String>,
    /// Changed added files explicitly authorized for deletion. The field name
    /// is retained for API compatibility;
    /// a hash mismatch alone cannot distinguish torn bytes from a user edit.
    pub torn_deleted: Vec<String>,
}

/// Roll a game back using the backup manifest as the sole restore authority.
pub fn rollback(game_root: &Path, opts: RollbackOptions) -> Result<RollbackReport> {
    let game_lock = super::lock::GameLock::acquire(game_root)?;
    let compiled = compiled_scripts(game_lock.root());
    let mut report = rollback_under_lock(&game_lock, opts)?;
    for (relative, ours) in compiled {
        let path = game_lock.root().join(&relative);
        if path.with_extension("rpy").exists() || !path.exists() {
            continue; // the script stays, or the patch had this file itself
        }
        let shown = relative.to_string_lossy().replace('\\', "/");
        report
            .messages
            .push(match ours.then(|| fs::remove_file(&path)) {
                Some(Ok(())) => format!("removed {shown}, compiled by the game from the patch"),
                Some(Err(error)) => format!("could not remove {shown}: {error}"),
                None => format!(
                "{shown} is still there without its script. Delete it if the translation still \
                 shows, unless your copy of the game came with it."
            ),
            });
    }
    Ok(report)
}

/// Scripts that Locust writes for itself: a compiled one is worth nothing alone.
const GENERATED: [&str; 2] = ["locust_languages.rpyc", "zzz_locust_translate.rpyc"];

/// The `.rpyc` files next to the scripts that the installed patch added, and whether
/// they can go with the patch. Ren'Py makes them, and loads them without their
/// source, so a translation can outlive its patch. Only Locust's own scripts qualify,
/// when the file ends with the MD5 of the installed one: the receipt does not tell
/// whether the game came with a compiled script that was replaced since. When the
/// patch itself replaced the compiled script, the undo puts the original back.
fn compiled_scripts(game_root: &Path) -> Vec<(std::path::PathBuf, bool)> {
    use md5::{Digest, Md5};
    let store = PatchStore::new(game_root);
    let Ok(mut status) = store.status() else {
        return Vec::new();
    };
    if let Ok(Some(backup)) = store.read_backup_manifest() {
        if absent_before(&store, &mut status, &backup).is_err() {
            return Vec::new(); // the undo refuses it and says why
        }
    }
    let PatchStatus::Patched(receipt) = status else {
        return Vec::new();
    };
    let added = receipt.added.iter().filter_map(|file| {
        let source = safe_stored_rel(&file.path).ok()?;
        (source.extension()? == "rpy").then_some(source)
    });
    added
        .filter_map(|source| {
            let relative = source.with_extension("rpyc");
            super::zipsec::ensure_no_links(game_root, &source).ok()?;
            super::zipsec::ensure_no_links(game_root, &relative).ok()?;
            let compiled = game_root.join(&relative);
            let key = case_fold_key(&relative);
            let replaced = |file: &ReceiptReplaced| case_fold_key(Path::new(&file.path)) == key;
            if receipt.replaced.iter().any(replaced) || !compiled.is_file() {
                return None;
            }
            let ours = GENERATED.iter().any(|name| relative.ends_with(name))
                && fs::read(game_root.join(&source)).is_ok_and(|script| {
                    fs::read(&compiled).is_ok_and(|bytes| bytes.ends_with(&Md5::digest(&script)))
                });
            Some((relative, ours))
        })
        .collect()
}

/// Run rollback's preflight and classify deletions without changing game files.
pub fn preview_rollback(game_root: &Path, opts: RollbackOptions) -> Result<RollbackReport> {
    let game_lock = super::lock::GameLock::acquire(game_root)?;
    let mut report = rollback_under_lock_impl(&game_lock, opts, true)?;
    if report.aborted_edited.is_empty() {
        for (relative, _) in compiled_scripts(game_lock.root())
            .into_iter()
            .filter(|(_, ours)| *ours)
        {
            report.messages.push(format!(
                "{} was compiled by the game from the patch and will be removed",
                relative.to_string_lossy().replace('\\', "/")
            ));
        }
    }
    Ok(report)
}

/// An install that stopped while it saved the originals has no record yet, and
/// every saved file is in the game as it was, except the one that was being
/// written. Dropping such a backup loses nothing.
fn saved_nothing_new(store: &PatchStore, game_root: &Path) -> Result<bool> {
    for record in [
        store.backup_manifest_path(),
        store.receipt_path(),
        store.journal_path(),
    ] {
        if !matches!(record.try_exists(), Ok(false)) {
            return Ok(false); // a record that cannot be read is not a missing one
        }
    }
    let files = store.backup_files_dir();
    let (mut saved, mut unfinished) = (0usize, 0usize);
    for entry in walkdir::WalkDir::new(&files).follow_links(false) {
        let Ok(entry) = entry else {
            return Ok(false);
        };
        if entry.file_type().is_dir() {
            continue;
        }
        let relative = entry.path().strip_prefix(&files).unwrap_or(entry.path());
        if !entry.file_type().is_file() {
            return Ok(false);
        }
        match compare_copy(entry.path(), &game_root.join(relative)) {
            Ok(Saved::Whole) => {}
            Ok(Saved::Unfinished) => unfinished += 1,
            _ => return Ok(false),
        }
        saved += 1;
    }
    // Each copy is checked before the next one starts.
    Ok(saved > 0 && unfinished <= 1)
}

enum Saved {
    Whole,
    Unfinished,
    Other,
}

/// A copy of `original` that was not finished ends early, or has zeros from some
/// point on.
fn compare_copy(saved: &Path, original: &Path) -> std::io::Result<Saved> {
    use std::io::Read;
    let (length, full) = (fs::metadata(saved)?.len(), fs::metadata(original)?.len());
    if length > full {
        return Ok(Saved::Other);
    }
    let mut saved = fs::File::open(saved)?;
    let mut original = std::io::BufReader::new(fs::File::open(original)?);
    let (mut copied, mut expected) = (vec![0u8; 1 << 16], vec![0u8; 1 << 16]);
    let mut same = true;
    loop {
        let count = saved.read(&mut copied)?;
        if count == 0 {
            return Ok(match same && length == full {
                true => Saved::Whole,
                false => Saved::Unfinished,
            });
        }
        let mut rest = &copied[..count];
        if same {
            original.read_exact(&mut expected[..count])?;
            let equal = rest
                .iter()
                .zip(&expected[..count])
                .take_while(|(left, right)| left == right)
                .count();
            rest = &rest[equal..];
            same = rest.is_empty();
        }
        if rest.iter().any(|byte| *byte != 0) {
            return Ok(Saved::Other);
        }
    }
}

/// Caller must hold GameLock for this canonical root across the complete
/// rollback-and-reapply transition. Never reenter the public locking wrapper.
pub(super) fn rollback_under_lock(
    game_lock: &super::lock::GameLock,
    opts: RollbackOptions,
) -> Result<RollbackReport> {
    rollback_under_lock_impl(game_lock, opts, false)
}

fn rollback_under_lock_impl(
    game_lock: &super::lock::GameLock,
    opts: RollbackOptions,
    dry_run: bool,
) -> Result<RollbackReport> {
    crate::injection_transaction::ensure_no_pending_under_lock(game_lock)?;
    let game_root = game_lock.root();
    super::zipsec::ensure_safe_store(game_root)?;
    let store = PatchStore::new(game_root);
    let mut status = store.status()?;
    // One immutable restore plan, validated in every state before the first
    // added-file deletion, restored destination, or rolling-back marker.
    let backup_manifest = store.read_backup_manifest()?;
    if let Some(backup) = &backup_manifest {
        absent_before(&store, &mut status, backup)?;
    }
    if let Some(backup) = &backup_manifest {
        let replaced = match &status {
            PatchStatus::Patched(receipt) => &receipt.replaced[..],
            PatchStatus::Interrupted(journal) => &journal.plan.replaced[..],
            _ => &[][..],
        };
        preflight_backup_inventory(&store, backup, replaced)?;
        store
            .preflight_restore(backup)
            .map_err(|error| match error {
                LocustError::PatchBackupIncomplete(detail) => {
                    LocustError::PatchBackupIncomplete(format!("{detail} — nothing was changed"))
                }
                LocustError::PatchError(detail) => {
                    LocustError::PatchError(format!("{detail} — nothing was changed"))
                }
                other => other,
            })?;
    }
    let (added, dirs) = match &status {
        PatchStatus::Patched(receipt) => (&receipt.added[..], &receipt.created_dirs[..]),
        PatchStatus::Interrupted(journal) => {
            (&journal.plan.added[..], &journal.plan.created_dirs[..])
        }
        _ => (&[][..], &[][..]),
    };
    for path in added.iter().map(|file| &file.path).chain(dirs.iter()) {
        match super::zipsec::ensure_no_links(game_root, &safe_stored_rel(path)?) {
            Err(LocustError::IoError(error)) if nothing_can_be_there(&error) => {}
            Err(LocustError::IoError(error)) => {
                return Err(LocustError::PatchError(format!(
                    "cannot look at {path}: {error} — nothing was changed"
                )));
            }
            checked => checked?,
        }
    }

    match status {
        PatchStatus::NotPatched => {
            if !dry_run {
                store.remove_all()?; // what an earlier undo had no time to delete
            }
            Ok(RollbackReport {
                restored: 0,
                deleted: 0,
                baseline: None,
                messages: vec!["not patched — nothing to do".into()],
                aborted_edited: vec![],
                torn_deleted: vec![],
            })
        }
        PatchStatus::Unknown => {
            // S6a: valid backup, no receipt → restore-only with force/confirm.
            if let Some(bm) = &backup_manifest {
                if !opts.delete_modified_added {
                    return Err(LocustError::PatchVerificationFailed(
                        "backup exists but receipt is missing — added files cannot be identified. \
                         Pass --force to restore replaced files only (patch-added files may remain)."
                            .into(),
                    ));
                }
                return restore_manifest_only(&store, bm, vec![], true, dry_run);
            }
            if saved_nothing_new(&store, game_root)? {
                if !dry_run {
                    store.remove_all()?;
                }
                return Ok(RollbackReport {
                    restored: 0,
                    deleted: 0,
                    baseline: None,
                    messages: vec![
                        "the install stopped before it changed the game — nothing to restore"
                            .into(),
                    ],
                    aborted_edited: vec![],
                    torn_deleted: vec![],
                });
            }
            Err(LocustError::PatchBackupIncomplete(
                "no backup found — factory pristine is unrecoverable".into(),
            ))
        }
        PatchStatus::Interrupted(journal) => {
            // Journal-driven path.
            let Some(bm) = &backup_manifest else {
                return Err(LocustError::PatchBackupIncomplete(
                    "interrupted apply has no valid backup/manifest.json — refusing".into(),
                ));
            };
            // Somebody may let a launcher repair or update the game after the crash.
            let overwritten = check_changed(
                game_root,
                &journal.plan.replaced,
                &journal.plan.added,
                bm,
                &opts,
            )?;
            // Interruption cannot prove ownership of changed bytes: the user may
            // have edited a file after the crash.
            let (delete_set, edited, unreadable) =
                classify_added(game_root, &journal.plan.added, bm)?;

            if !edited.is_empty() && !opts.delete_modified_added {
                return Ok(RollbackReport {
                    restored: 0,
                    deleted: 0,
                    baseline: Some(bm.baseline),
                    messages: std::iter::once(format!(
                        "abort: {} added file(s) differ from the interrupted patch — pass --force to delete them",
                        edited.len()
                    ))
                    .chain(unreadable)
                    .collect(),
                    aborted_edited: edited,
                    torn_deleted: vec![],
                });
            }

            if dry_run {
                return Ok(RollbackReport {
                    restored: bm.files.len(),
                    deleted: delete_set.len(),
                    baseline: Some(bm.baseline),
                    messages: std::iter::once(
                        "dry-run: interrupted apply can be rolled back".to_string(),
                    )
                    .chain(overwritten)
                    .collect(),
                    aborted_edited: vec![],
                    torn_deleted: edited,
                });
            }

            // Classification and restore preflight completed without mutation.
            let mut j = journal.clone();
            j.state = JournalState::RollingBack;
            store.write_journal(&j)?;

            delete_added(game_root, &delete_set, &journal.plan.added, &opts)?;

            let mut restored = 0usize;
            for entry in &bm.files {
                store.restore_file(entry)?;
                restored += 1;
            }

            remove_empty_dirs(game_root, &journal.plan.created_dirs);

            let baseline = bm.baseline;
            store.remove_all()?;

            Ok(RollbackReport {
                restored,
                deleted: delete_set.len(),
                baseline: Some(baseline),
                messages: std::iter::once(
                    "interrupted apply rolled back to backup baseline".to_string(),
                )
                .chain(overwritten)
                .collect(),
                aborted_edited: vec![],
                torn_deleted: edited,
            })
        }
        PatchStatus::Patched(receipt) => {
            let Some(bm) = &backup_manifest else {
                // S8: receipt present, manifest missing — never force-overridable.
                return Err(LocustError::PatchBackupIncomplete(
                    "receipt present but backup/manifest.json missing or invalid — nothing deleted. \
                     Restore the manifest from an external copy, or manually salvage backup/files/ \
                     and remove .locust/ (forfeits pristine)."
                        .into(),
                ));
            };

            let overwritten =
                check_changed(game_root, &receipt.replaced, &receipt.added, bm, &opts)?;

            let (delete_set, edited, unreadable) = classify_added(game_root, &receipt.added, bm)?;

            if !edited.is_empty() && !opts.delete_modified_added {
                return Ok(RollbackReport {
                    restored: 0,
                    deleted: 0,
                    baseline: Some(bm.baseline),
                    messages: std::iter::once(format!(
                        "abort: {} added file(s) were edited after apply — pass --force to delete them",
                        edited.len()
                    ))
                    .chain(unreadable)
                    .collect(),
                    aborted_edited: edited,
                    torn_deleted: vec![],
                });
            }

            if dry_run {
                return Ok(RollbackReport {
                    restored: bm.files.len(),
                    deleted: delete_set.len(),
                    baseline: Some(bm.baseline),
                    messages: std::iter::once("dry-run: patch can be rolled back".to_string())
                        .chain(overwritten)
                        .collect(),
                    aborted_edited: vec![],
                    torn_deleted: edited,
                });
            }

            // Journal rolling-back.
            // (receipt path has no journal usually; optional)

            delete_added(game_root, &delete_set, &receipt.added, &opts)?;

            let mut restored = 0usize;
            for entry in &bm.files {
                store.restore_file(entry)?;
                restored += 1;
            }

            remove_empty_dirs(game_root, &receipt.created_dirs);

            let baseline = bm.baseline;
            store.remove_all()?;

            let msg = match baseline {
                BackupBaseline::Pristine => "restored to verified pristine".to_string(),
                BackupBaseline::Unverified => {
                    "restored to pre-apply state, NOT verified pristine".to_string()
                }
            };

            Ok(RollbackReport {
                restored,
                deleted: delete_set.len(),
                baseline: Some(baseline),
                messages: std::iter::once(msg).chain(overwritten).collect(),
                aborted_edited: vec![],
                torn_deleted: edited,
            })
        }
    }
}

/// Refuses to undo over files that changed since, unless it is forced. Then the
/// message says which ones are lost.
fn check_changed(
    game_root: &Path,
    replaced: &[ReceiptReplaced],
    added: &[ReceiptAdded],
    backup: &BackupManifest,
    options: &RollbackOptions,
) -> Result<Option<String>> {
    let changed = changed_since(game_root, replaced, added, backup)?;
    if changed.is_empty() {
        return Ok(None);
    }
    let (count, names) = (changed.len(), shortened(&changed));
    if !options.delete_modified_added {
        return Err(LocustError::PatchVerificationFailed(format!(
            "{count} file(s) changed after the patch was installed, as after an update of the \
             game: {names}. Nothing was changed. Force puts back the files from before the patch"
        )));
    }
    Ok(Some(format!(
        "{count} file(s) had changed after the patch was installed; the ones from before \
         it take their place: {names}"
    )))
}

/// Files that the patch replaced and that are neither its own nor the original now.
/// After an update of the game, the backup is of the older version. A file that
/// is gone, or that cannot be read, is left to the restore. Ren'Py compiles its
/// scripts again when it starts, so a compiled one next to its script says nothing.
fn changed_since(
    game_root: &Path,
    replaced: &[ReceiptReplaced],
    added: &[ReceiptAdded],
    backup: &BackupManifest,
) -> Result<Vec<String>> {
    let installed: HashMap<_, _> = replaced
        .iter()
        .map(|file| (case_fold_key(Path::new(&file.path)), &file.patched_sha256))
        .collect();
    let mut changed = Vec::new();
    for original in &backup.files {
        let relative = safe_stored_rel(&original.path)?;
        let Some(patched) = installed.get(&case_fold_key(&relative)) else {
            continue;
        };
        let target = game_root.join(&relative);
        let source = match relative
            .extension()
            .and_then(|extension| extension.to_str())
        {
            Some(extension) if extension.eq_ignore_ascii_case("rpyc") => Some("rpy"),
            Some(extension) if extension.eq_ignore_ascii_case("rpymc") => Some("rpym"),
            _ => None,
        };
        // An undo that was cut may have deleted the script that the patch added.
        let compiled = source.is_some_and(|extension| {
            let script = relative.with_extension(extension);
            let key = case_fold_key(&script);
            game_root.join(&script).is_file()
                || added
                    .iter()
                    .any(|file| case_fold_key(Path::new(&file.path)) == key)
        });
        if compiled || !target.is_file() {
            continue;
        }
        if sha256_path(&target).is_ok_and(|hash| hash != **patched && hash != original.sha256) {
            changed.push(original.path.clone());
        }
    }
    Ok(changed)
}

/// The first names of a list that can be long.
fn shortened(paths: &[String]) -> String {
    const SHOWN: usize = 5;
    let mut text = paths[..paths.len().min(SHOWN)].join(", ");
    if paths.len() > SHOWN {
        text += &format!(" and {} more", paths.len() - SHOWN);
    }
    text
}

/// The system refuses the name, or a parent is a file now (Unix says so; Windows
/// says "not found"). An older version could record such a file but not create it.
fn nothing_can_be_there(error: &std::io::Error) -> bool {
    matches!(
        error.kind(),
        std::io::ErrorKind::InvalidFilename | std::io::ErrorKind::NotADirectory
    )
}

/// The added files to delete, those that are not as the patch left them, and a
/// message for each one that cannot be read. Those are deleted first: what
/// blocks the reading often blocks the deletion too, and then nothing else has
/// changed. A file that the backup lists is restored instead (R1).
fn classify_added(
    game_root: &Path,
    added: &[ReceiptAdded],
    backup: &BackupManifest,
) -> Result<(Vec<String>, Vec<String>, Vec<String>)> {
    let saved: HashSet<_> = backup.files.iter().map(|file| &file.path).collect();
    let (mut delete, mut edited, mut unreadable) = (Vec::new(), Vec::new(), Vec::new());
    for file in added.iter().filter(|file| !saved.contains(&file.path)) {
        let target = game_root.join(safe_stored_rel(&file.path)?);
        if !target.is_file() {
            continue;
        }
        match sha256_path(&target) {
            Ok(hash) if hash == file.patched_sha256 => {}
            Ok(_) => edited.push(file.path.clone()),
            Err(error) => {
                edited.push(file.path.clone());
                unreadable.push(format!("{} cannot be read: {error}", file.path));
                delete.insert(0, file.path.clone());
                continue;
            }
        }
        delete.push(file.path.clone());
    }
    Ok((delete, edited, unreadable))
}

/// Without force, each file is hashed again right before every attempt: whoever
/// held it, or the one before it, may have saved an edit, which is in no backup.
fn delete_added(
    game_root: &Path,
    paths: &[String],
    added: &[ReceiptAdded],
    opts: &RollbackOptions,
) -> Result<()> {
    for path in paths {
        let target = game_root.join(safe_stored_rel(path)?);
        if target.is_file() {
            let unchanged = || {
                if opts.delete_modified_added {
                    return Ok(());
                }
                let hash = match sha256_path(&target) {
                    Err(LocustError::IoError(error)) => return Err(error),
                    hash => hash.map_err(|error| std::io::Error::other(error.to_string()))?,
                };
                let known = |file: &ReceiptAdded| file.path == *path && file.patched_sha256 == hash;
                if added.iter().any(known) {
                    return Ok(());
                }
                Err(std::io::Error::other("the file changed meanwhile"))
            };
            let deleted =
                super::stream::when_free(|| unchanged().and_then(|()| fs::remove_file(&target)));
            deleted.map_err(|error| {
                LocustError::PatchError(format!(
                    "cannot delete {path}: {error}. Close what uses it and undo again to finish"
                ))
            })?;
        }
    }
    Ok(())
}

/// Remove the folders that the install created, if nothing else is in them.
fn remove_empty_dirs(game_root: &Path, created: &[String]) {
    let mut dirs: Vec<PathBuf> = created
        .iter()
        .filter_map(|dir| safe_stored_rel(dir).ok())
        .collect();
    // A folder is empty only once the ones inside it are gone.
    dirs.sort_by_key(|dir| std::cmp::Reverse(dir.components().count()));
    for dir in dirs {
        let path = game_root.join(dir);
        if path.is_dir() {
            let _ = fs::remove_dir(&path); // only if empty
        }
    }
}

/// A forced install writes a file that the game should have but lacks. It is recorded
/// as replaced, with nothing in the backup: undoing it is deleting it, as an added one.
/// A copy that the backup has but does not list is an original that a later install
/// found there: that file stays as it is, for the check that refuses the undo.
fn absent_before(
    store: &PatchStore,
    status: &mut PatchStatus,
    backup: &BackupManifest,
) -> Result<()> {
    let (replaced, added) = match status {
        PatchStatus::Patched(receipt) if receipt.forced => {
            (&mut receipt.replaced, &mut receipt.added)
        }
        PatchStatus::Interrupted(journal) if journal.plan.forced => {
            (&mut journal.plan.replaced, &mut journal.plan.added)
        }
        _ => return Ok(()),
    };
    let mut saved = HashSet::new();
    for file in &backup.files {
        saved.insert(case_fold_key(&safe_stored_rel(&file.path)?));
    }
    for file in std::mem::take(replaced) {
        let relative = safe_stored_rel(&file.path)?;
        let copy = store.backup_files_dir().join(&relative);
        // Installing twice saves the file of the patch itself: that is no original.
        let no_copy = match fs::symlink_metadata(&copy) {
            Ok(meta) => {
                meta.is_file() && sha256_path(&copy).is_ok_and(|hash| hash == file.patched_sha256)
            }
            Err(error) => {
                error.kind() == std::io::ErrorKind::NotFound || nothing_can_be_there(&error)
            }
        };
        if saved.contains(&case_fold_key(&relative)) || !no_copy {
            replaced.push(file);
            continue;
        }
        // The user put the original there since: it is not a file of the patch.
        let target = store.game_root().join(&relative);
        if file.original_sha256.is_some() && target.is_file() {
            // Another program may hold it: it could be that original.
            let hash = sha256_path(&target).map_err(|error| {
                let path = &file.path;
                LocustError::PatchError(format!(
                    "cannot read {path}: {error} — nothing was changed"
                ))
            })?;
            if file.original_sha256 == Some(hash) {
                continue;
            }
        }
        added.push(ReceiptAdded {
            path: file.path,
            patched_sha256: file.patched_sha256,
        });
    }
    Ok(())
}

/// The manifest remains the restore authority, but cannot silently omit an
/// original required by the receipt or journal. Normalize stored paths just as
/// restoration does so spelling aliases cannot hide ambiguous entries.
fn preflight_backup_inventory(
    store: &PatchStore,
    backup: &BackupManifest,
    replaced: &[ReceiptReplaced],
) -> Result<()> {
    let mut inventory = HashMap::new();
    for entry in &backup.files {
        let rel = safe_stored_rel(&entry.path)?;
        let (_, count) = inventory.entry(case_fold_key(&rel)).or_insert((rel, 0));
        *count += 1;
    }
    let mut problems = Vec::new();
    for entry in replaced {
        let rel = safe_stored_rel(&entry.path)?;
        match inventory.get(&case_fold_key(&rel)) {
            Some((_, count)) if *count > 1 => problems.push(format!(
                "ambiguous backup entries ({count}): {}",
                entry.path
            )),
            // Require the same normalized spelling even on case-sensitive
            // filesystems; case folding above only detects portable aliases.
            Some((stored_rel, _)) if stored_rel == &rel => {
                if !store.backup_files_dir().join(&rel).is_file() {
                    problems.push(format!("missing backup payload: {}", entry.path));
                }
            }
            _ => problems.push(format!("missing backup entry: {}", entry.path)),
        }
    }
    if !problems.is_empty() {
        return Err(LocustError::PatchBackupIncomplete(format!(
            "{} — refusing rollback; nothing was changed",
            problems.join("; ")
        )));
    }
    Ok(())
}

fn restore_manifest_only(
    store: &PatchStore,
    bm: &super::manifest::BackupManifest,
    delete_set: Vec<String>,
    note_added_may_remain: bool,
    dry_run: bool,
) -> Result<RollbackReport> {
    if dry_run {
        return Ok(RollbackReport {
            restored: bm.files.len(),
            deleted: delete_set.len(),
            baseline: Some(bm.baseline),
            messages: vec![
                "dry-run: restore is possible, but patch-added files may remain without a receipt"
                    .into(),
            ],
            aborted_edited: vec![],
            torn_deleted: vec![],
        });
    }
    for p in &delete_set {
        let target = store
            .game_root()
            .join(p.replace('/', std::path::MAIN_SEPARATOR_STR));
        if target.is_file() {
            super::stream::when_free(|| fs::remove_file(&target))?;
        }
    }
    let mut restored = 0usize;
    for entry in &bm.files {
        store.restore_file(entry)?;
        restored += 1;
    }
    let baseline = bm.baseline;
    store.remove_all()?;
    let mut messages = vec!["restored files from backup manifest".into()];
    if note_added_may_remain {
        messages.push(
            "patch-added files may remain — they could not be identified without a receipt".into(),
        );
    }
    Ok(RollbackReport {
        restored,
        deleted: delete_set.len(),
        baseline: Some(baseline),
        messages,
        aborted_edited: vec![],
        torn_deleted: vec![],
    })
}
