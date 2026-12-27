//! Recoverable Direct/Add injection, independent of installed ZIP patch receipts.
//!
//! Plugins run in an independent full copy: they may write in place, discover
//! extra containers, and emit unreported files. Only the inventory difference is
//! installed. Originals and a durable plan precede every game mutation. This
//! costs a full work copy plus changed-file originals, in addition to the legacy
//! user backup. No hardlinks are used. Recovery never writes a project database.
use crate::{
    backup::{bounded_file_work, file_worker_count, progress, BackupManager},
    database::sha256_file,
    error::{LocustError, Result},
    extraction::InjectionReport,
    patch::{
        stream::rename_when_free_if,
        zipsec::{ensure_no_links, safe_stored_rel},
        GameLock, PatchStore,
    },
};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::{self, File},
    path::{Path, PathBuf},
};

pub const STORE_DIR: &str = ".locust-injections";
const SCHEMA: u32 = 1;

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InjectionMode {
    Direct,
    Add,
}

/// Committed transaction evidence, not a claim that current game bytes were verified.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AppliedInjection {
    pub transaction_id: String,
    pub mode: Option<InjectionMode>,
    pub language: Option<String>,
    pub applied_at: Option<chrono::DateTime<chrono::Utc>>,
    pub changed_files: usize,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct GameInjectionStatus {
    pub injections: Vec<AppliedInjection>,
    pub injection_pending: bool,
}

const MAX_METADATA_BYTES: u64 = 64 * 1024 * 1024;
const MAX_FILES: usize = 200_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum InjectionPhase {
    Preparing,
    Applying,
    CommittedUnrecorded,
    RollingBack,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RecoveryConflict {
    pub path: String,
    pub reason: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PendingInjection {
    pub transaction_id: String,
    pub phase: InjectionPhase,
    pub format: String,
    pub language: Option<String>,
    pub changed_files: usize,
    pub backup_path: PathBuf,
    pub conflicts: Vec<RecoveryConflict>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectionStatus {
    pub game_root: PathBuf,
    pub pending: Option<PendingInjection>,
    #[serde(default)]
    pub applied: Vec<AppliedInjection>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct InjectionRecoveryOptions {
    #[serde(default)]
    pub force: bool,
    /// Bind a reviewed recovery to its operation. Checked under the game lock,
    /// before any mutation; a stale UI must never recover a newer injection.
    #[serde(default)]
    pub expected_transaction_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InjectionRecoveryReport {
    pub transaction_id: Option<String>,
    pub restored: usize,
    pub removed: usize,
    pub preserved_conflicts: Vec<PathBuf>,
    pub messages: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Fingerprint {
    sha256: String,
    size: u64,
    readonly: bool,
    unix_mode: Option<u32>,
}

impl Fingerprint {
    /// The same content after [`make_writable`].
    fn writable(&self) -> Self {
        Self {
            sha256: self.sha256.clone(),
            size: self.size,
            readonly: false,
            unix_mode: self
                .unix_mode
                .map(|mode| if self.readonly { mode | 0o200 } else { mode }),
        }
    }
}

/// For a private copy of a game file: the owner can write it.
#[cfg_attr(windows, allow(clippy::permissions_set_readonly_false))]
pub(crate) fn make_writable(path: &Path) -> std::io::Result<()> {
    let mut permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        permissions.set_mode(permissions.mode() | 0o200);
    }
    #[cfg(not(unix))]
    permissions.set_readonly(false);
    fs::set_permissions(path, permissions)
}

/// Windows records no mode, and a copy to another system keeps neither the mode nor
/// the read-only mark. Records of two systems are compared by content.
impl PartialEq for Fingerprint {
    fn eq(&self, other: &Self) -> bool {
        let same_system = self.unix_mode.is_some() == other.unix_mode.is_some();
        self.size == other.size
            && self.sha256 == other.sha256
            && (!same_system
                || (self.readonly == other.readonly && self.unix_mode == other.unix_mode))
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
struct Inventory {
    files: BTreeMap<String, Fingerprint>,
    dirs: BTreeSet<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoreMarker {
    schema_version: u32,
    kind: String,
    game_root: PathBuf,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Active {
    #[serde(default)]
    mode: Option<InjectionMode>,
    schema_version: u32,
    transaction_id: String,
    game_root: PathBuf,
    format: String,
    language: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
enum Phase {
    Preparing,
    Applying,
    CommittedUnrecorded,
    RollingBack,
    Completed,
    // Auxiliary file operations use recovery, but are not Direct/Add evidence.
    FilesCompleted,
    Aborted,
    RolledBack,
}

impl Phase {
    fn pending(&self) -> Option<InjectionPhase> {
        match self {
            Self::Preparing => Some(InjectionPhase::Preparing),
            Self::Applying => Some(InjectionPhase::Applying),
            Self::CommittedUnrecorded => Some(InjectionPhase::CommittedUnrecorded),
            Self::RollingBack => Some(InjectionPhase::RollingBack),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Change {
    path: String,
    original: Option<Fingerprint>,
    result: Fingerprint,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct Plan {
    schema_version: u32,
    transaction_id: String,
    game_root: PathBuf,
    /// Missing in old journals: they cannot establish a backup time boundary.
    #[serde(default)]
    prepared_at: Option<chrono::DateTime<chrono::Utc>>,
    files: Vec<Change>,
    created_dirs: Vec<String>,
}

#[derive(Debug)]
struct Operation {
    root: PathBuf,
    directory: PathBuf,
    active: Active,
    phase: Phase,
}

fn error(message: impl Into<String>) -> LocustError {
    LocustError::InjectionError(message.into())
}

fn root_for(selection: &Path) -> Result<PathBuf> {
    let selected = selection.canonicalize()?;
    if selected.is_dir() {
        Ok(selected)
    } else if selected.is_file() {
        Ok(selected
            .parent()
            .ok_or_else(|| error("selected file has no parent"))?
            .to_owned())
    } else {
        Err(error(
            "injection selection must be a regular file or directory",
        ))
    }
}

fn fingerprint(path: &Path) -> Result<Fingerprint> {
    let (sha256, size) = sha256_file(path)?;
    let permissions = fs::metadata(path)?.permissions();
    #[cfg(unix)]
    let unix_mode = {
        use std::os::unix::fs::PermissionsExt;
        Some(permissions.mode() & 0o7777)
    };
    #[cfg(not(unix))]
    let unix_mode = None;
    Ok(Fingerprint {
        sha256,
        size,
        readonly: permissions.readonly(),
        unix_mode,
    })
}

fn read<T: serde::de::DeserializeOwned>(path: &Path) -> Result<T> {
    let meta = fs::symlink_metadata(path)?;
    if !meta.is_file() || meta.len() > MAX_METADATA_BYTES {
        return Err(error(format!(
            "invalid or oversized recovery metadata: {}",
            path.display()
        )));
    }
    ensure_no_links(
        path.parent()
            .ok_or_else(|| error("metadata has no parent"))?,
        Path::new(path.file_name().unwrap()),
    )?;
    serde_json::from_slice(&fs::read(path)?)
        .map_err(|e| error(format!("invalid recovery metadata {}: {e}", path.display())))
}

fn publish<T: Serialize>(root: &Path, path: &Path, value: &T) -> Result<()> {
    PatchStore::new(root).write_durable_json(path, value)
}

/// True only for a recognized store. Unknown similarly named user directories
/// are errors, never adopted, swept or excluded by filename alone.
pub fn validate_store(game_root: &Path) -> Result<bool> {
    Ok(store_root(game_root)?.is_some())
}

/// The game folder recorded when the store was created, or `None` without one.
/// It identifies the store and stays the same when the user moves or renames the
/// game: every file the store names is relative to the folder that holds it now.
/// Each record must carry this same path, so one copied in from another game's
/// store is refused. The path can be of another system, after the game was
/// injected on Windows and copied to Linux: it is only compared, never opened.
pub fn store_root(game_root: &Path) -> Result<Option<PathBuf>> {
    let root = game_root.canonicalize()?;
    let store = root.join(STORE_DIR);
    ensure_no_links(&root, Path::new(STORE_DIR))?;
    match fs::symlink_metadata(&store) {
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(e.into()),
        Ok(meta) if !meta.is_dir() => {
            return Err(error("injection recovery store is not a directory"))
        }
        Ok(_) => {}
    }
    let marker: StoreMarker = read(&store.join("store.json"))?;
    if marker.schema_version != SCHEMA
        || marker.kind != "locust-injection-store"
        || !crate::database::is_absolute_anywhere(&marker.game_root)
    {
        return Err(error(
            "unrecognized injection recovery store; preserve it for diagnosis",
        ));
    }
    Ok(Some(marker.game_root))
}

fn load_active(root: &Path) -> Result<Option<Active>> {
    let Some(recorded_root) = store_root(root)? else {
        return Ok(None);
    };
    let active_path = root.join(STORE_DIR).join("active.json");
    if !active_path.try_exists()? {
        return Ok(None);
    }
    let active: Active = read(&active_path)?;
    if active.schema_version != SCHEMA
        || active.game_root != recorded_root
        || uuid::Uuid::parse_str(&active.transaction_id)
            .map(|v| v.to_string())
            .ok()
            .as_ref()
            != Some(&active.transaction_id)
    {
        return Err(error("invalid active injection identity/root"));
    }
    Ok(Some(active))
}

fn load(root: &Path) -> Result<Option<Operation>> {
    let Some(active) = load_active(root)? else {
        return Ok(None);
    };
    let rel = Path::new(STORE_DIR)
        .join("operations")
        .join(&active.transaction_id);
    ensure_no_links(root, &rel)?;
    let directory = root.join(rel);
    let phase = read(&directory.join("phase.json"))?;
    Ok(Some(Operation {
        root: root.to_owned(),
        directory,
        active,
        phase,
    }))
}

/// Unpublished staging metadata is never a generation. Legacy UUID directories
/// without a phase are remnants only when empty (or carrying a valid identity).
/// No plan, originals, links, or unexpected children may be swept as preparation.
fn history_phase(root: &Path, entry: &fs::DirEntry) -> Result<Option<Phase>> {
    let name = entry.file_name().to_string_lossy().into_owned();
    let staged = name.starts_with(".locust-stage-");
    let id = name.strip_prefix(".locust-stage-").unwrap_or(&name);
    if uuid::Uuid::parse_str(id)
        .map(|v| v.to_string())
        .ok()
        .as_deref()
        != Some(id)
    {
        return Err(error("invalid injection history identity"));
    }
    let relative = Path::new(STORE_DIR).join("operations").join(&name);
    ensure_no_links(root, &relative)?;
    match inspect_history_phase(root, &entry.path(), id, staged) {
        // Status is lock-free: publication or guard cleanup can remove a
        // staging name after read_dir returned it. Published names stay strict.
        Err(LocustError::IoError(e)) if staged && e.kind() == std::io::ErrorKind::NotFound => {
            Ok(None)
        }
        result => result,
    }
}

fn inspect_history_phase(
    root: &Path,
    directory: &Path,
    id: &str,
    staged: bool,
) -> Result<Option<Phase>> {
    if !fs::symlink_metadata(directory)?.is_dir() {
        return Err(error("injection history entry is not a directory"));
    }
    if !staged {
        match fs::symlink_metadata(directory.join("phase.json")) {
            Ok(_) => return read(&directory.join("phase.json")).map(Some),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(e.into()),
        }
    }
    if load_active(root)?.is_some_and(|active| active.transaction_id == id) {
        return Err(error(
            "active injection cannot be treated as an initialization remnant",
        ));
    }
    for child in fs::read_dir(directory)? {
        let child = child?;
        let name = child.file_name();
        ensure_no_links(directory, Path::new(&name))?;
        let metadata = fs::symlink_metadata(child.path())?;
        if !metadata.is_file()
            || metadata.len() > MAX_METADATA_BYTES
            || !(name == "identity.json" || staged && name == "phase.json")
        {
            return Err(error(
                "injection initialization remnant contains unrecognized data",
            ));
        }
        // Staged files can be partial writes: they were never published. A
        // legacy operation identity, if present, must still bind to this game.
        if !staged {
            let identity: Active = read(&child.path())?;
            if identity.schema_version != SCHEMA
                || identity.transaction_id != id
                || Some(identity.game_root) != store_root(root)?
            {
                return Err(error("invalid injection initialization identity"));
            }
        }
    }
    Ok(None)
}

fn cleanup_initialization_remnants(root: &Path, messages: &mut Vec<String>) -> Result<()> {
    if !validate_store(root)? {
        return Ok(());
    }
    let relative = Path::new(STORE_DIR).join("operations");
    ensure_no_links(root, &relative)?;
    let directory = root.join(relative);
    if !directory.try_exists()? {
        return Ok(());
    }
    // Validate the entire scan before removing even an empty remnant.
    let mut remnants = Vec::new();
    for entry in fs::read_dir(&directory)? {
        let entry = entry?;
        if history_phase(root, &entry)?.is_none() {
            remnants.push(entry.path());
        }
    }
    for remnant in remnants {
        if fs::read_dir(&remnant)?.next().transpose()?.is_some() {
            messages.push(format!(
                "kept removable injection initialization remnant: {}",
                display_path(&remnant).display()
            ));
        } else {
            // Nonrecursive deletion also refuses a child added after the scan.
            fs::remove_dir(&remnant)?;
            messages.push(format!(
                "removed empty injection initialization remnant: {}",
                display_path(&remnant).display()
            ));
        }
    }
    Ok(())
}

pub fn ensure_no_pending(game_path: &Path) -> Result<()> {
    let lock = GameLock::acquire(&root_for(game_path)?)?;
    ensure_no_pending_under_lock(&lock)
}

pub fn ensure_no_pending_under_lock(lock: &GameLock) -> Result<()> {
    crate::backup::refuse_unfinished_restore(lock.root(), None)?;
    ensure_no_injection_pending(lock)
}

pub(crate) fn ensure_no_injection_pending(lock: &GameLock) -> Result<()> {
    if let Some(operation) = load(lock.root())? {
        if operation.phase.pending().is_some() {
            return Err(error(format!("injection {} is unfinished ({:?}); inspect injection status and recover before modifying this game", operation.active.transaction_id, operation.phase)));
        }
    }
    Ok(())
}

/// Evidence only, never inferred from a filename or from a plugin's report.
#[derive(Default)]
pub(crate) struct CreatedOutputs {
    pub files: BTreeSet<PathBuf>,
    pub hashes: BTreeMap<PathBuf, BTreeSet<(String, u64)>>,
    pub directories: BTreeSet<PathBuf>,
}

pub(crate) fn output_key(path: &Path) -> PathBuf {
    #[cfg(any(target_os = "windows", target_os = "macos"))]
    {
        PathBuf::from(crate::database::fold_path_case(
            &path.to_string_lossy().replace('\\', "/"),
        ))
    }
    #[cfg(not(any(target_os = "windows", target_os = "macos")))]
    path.to_owned()
}

/// The key among `known` of a path that `output_key` wrote, maybe on a system
/// that treats capital letters differently.
fn this_system_key(written: &Path, known: &BTreeSet<PathBuf>) -> Option<PathBuf> {
    let key = output_key(written);
    if known.contains(&key) {
        return Some(key);
    }
    let folded = |path: &Path| path.to_string_lossy().to_lowercase();
    let mut same = known.iter().filter(|path| folded(path) == folded(written));
    same.next().filter(|_| same.next().is_none()).cloned()
}

/// Read all completed operations under the caller's game lock. A plan records
/// absence (`original: None`) and every installed digest, including subsequent
/// injections into that file. Old undated plans grant no deletion authority.
pub(crate) fn created_outputs_since(
    lock: &GameLock,
    since: chrono::DateTime<chrono::Utc>,
) -> Result<CreatedOutputs> {
    let mut outputs = CreatedOutputs::default();
    let Some(recorded_root) = store_root(lock.root())? else {
        return Ok(outputs);
    };
    let relative = Path::new(STORE_DIR).join("operations");
    ensure_no_links(lock.root(), &relative)?;
    let directory = lock.root().join(relative);
    if !directory.try_exists()? {
        return Ok(outputs);
    }
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        let Some(phase) = history_phase(lock.root(), &entry)? else {
            continue;
        };
        if phase != Phase::Completed {
            continue;
        }
        let plan: Plan = read(&entry.path().join("plan.json"))?;
        if plan.schema_version != SCHEMA
            || plan.transaction_id != id
            || plan.game_root != recorded_root
            || plan.files.len() > MAX_FILES
            || plan.created_dirs.len() > MAX_FILES
        {
            return Err(error(
                "invalid completed injection plan version/identity/root/size",
            ));
        }
        let Some(prepared_at) = plan.prepared_at else {
            continue;
        };
        if prepared_at <= since {
            continue;
        }
        let mut seen = BTreeSet::new();
        for change in plan.files {
            let key = output_key(&safe_game_rel(&change.path)?);
            if !seen.insert(key.clone())
                || !valid_hash(&change.result)
                || change.original.as_ref().is_some_and(|v| !valid_hash(v))
            {
                return Err(error("invalid or duplicate completed injection file"));
            }
            if change.original.is_none() {
                outputs.files.insert(key.clone());
            }
            outputs
                .hashes
                .entry(key)
                .or_default()
                .insert((change.result.sha256, change.result.size));
        }
        let mut seen_dirs = BTreeSet::new();
        for dir in plan.created_dirs {
            let key = output_key(&safe_game_rel(&dir)?);
            if seen.contains(&key) || !seen_dirs.insert(key.clone()) {
                return Err(error("invalid duplicate completed injection directory"));
            }
            outputs.directories.insert(key);
        }
    }
    Ok(outputs)
}

/// Hash and size of the contents of each file.
type Contents = BTreeMap<PathBuf, BTreeSet<(String, u64)>>;

/// The contents that Locust wrote into each game file, and those that undoing an
/// injection put back. Any other content comes from outside of Locust.
pub(crate) fn known_contents(root: &Path) -> Result<Contents> {
    let mut known = Contents::new();
    let mut operations = committed_generations(root)?;
    // Other writes of Locust, such as the registration of a language.
    operations.extend(generations_in(root, false, Phase::FilesCompleted)?);
    for generation in operations {
        for change in generation.plan.files {
            let key = output_key(&safe_game_rel(&change.path)?);
            let original = change
                .original
                .filter(|_| generation.restored.contains(&key));
            let contents = original.into_iter().chain([change.result]);
            known
                .entry(key)
                .or_default()
                .extend(contents.map(|content| (content.sha256, content.size)));
        }
    }
    Ok(known)
}

/// Add uses the same transaction machinery, recording the user's selected mode.
pub(crate) fn run_add<B, T>(
    selection: &Path,
    plugin: &dyn crate::extraction::FormatPlugin,
    language: Option<&str>,
    backup: impl FnOnce() -> Result<B>,
    inject: impl FnOnce(&Path, &Path) -> Result<InjectionReport>,
    record: impl FnOnce(&InjectionReport, &B) -> Result<T>,
) -> Result<(B, InjectionReport, T)> {
    plugin.validate_source(selection)?;
    run_with_mode_hook(
        selection,
        (plugin.id(), language, InjectionMode::Add),
        backup,
        |work, selected, _| inject(work, selected),
        (record, |_, _, _| Ok(())),
        &mut |_| Ok(()),
    )
}

struct CommittedGeneration {
    directory: PathBuf,
    plan: Plan,
    restored: BTreeSet<PathBuf>,
}

/// Metadata-only, read-only scan. Never acquire a game lock or hash game files.
/// A phase marker is published atomically, and only Completed is applied evidence.
fn committed_generations(root: &Path) -> Result<Vec<CommittedGeneration>> {
    committed_generations_with(root, false)
}

fn committed_generations_with(
    root: &Path,
    refuse_pending: bool,
) -> Result<Vec<CommittedGeneration>> {
    generations_in(root, refuse_pending, Phase::Completed)
}

fn generations_in(
    root: &Path,
    refuse_pending: bool,
    wanted: Phase,
) -> Result<Vec<CommittedGeneration>> {
    let Some(recorded_root) = store_root(root)? else {
        return Ok(Vec::new());
    };
    let relative = Path::new(STORE_DIR).join("operations");
    ensure_no_links(root, &relative)?;
    let directory = root.join(relative);
    if !directory.try_exists()? {
        return Ok(Vec::new());
    }
    let mut generations = Vec::new();
    for entry in fs::read_dir(directory)? {
        let entry = entry?;
        let id = entry.file_name().to_string_lossy().into_owned();
        let Some(phase) = history_phase(root, &entry)? else {
            continue;
        };
        if refuse_pending && phase.pending().is_some() {
            return Err(error(
                "unfinished injection history; recover before resuming this project",
            ));
        }
        if phase != wanted {
            continue;
        }
        let plan: Plan = read(&entry.path().join("plan.json"))?;
        if plan.schema_version != SCHEMA
            || plan.transaction_id != id
            || plan.game_root != recorded_root
            || plan.files.len() > MAX_FILES
            || plan.created_dirs.len() > MAX_FILES
        {
            return Err(error(
                "invalid completed injection plan version/identity/root/size",
            ));
        }
        let mut seen = BTreeSet::new();
        for change in &plan.files {
            if !seen.insert(output_key(&safe_game_rel(&change.path)?))
                || !valid_hash(&change.result)
                || change.original.as_ref().is_some_and(|v| !valid_hash(v))
            {
                return Err(error("invalid or duplicate completed injection file"));
            }
        }
        let restored_path = entry.path().join("restored.json");
        let restored: BTreeSet<PathBuf> = if restored_path.try_exists()? {
            read(&restored_path)?
        } else {
            BTreeSet::new()
        };
        let restored = restored
            .iter()
            .map(|path| this_system_key(path, &seen))
            .collect::<Option<BTreeSet<_>>>()
            .ok_or_else(|| error("invalid restored injection paths"))?;
        generations.push(CommittedGeneration {
            directory: entry.path(),
            plan,
            restored,
        });
    }
    generations.sort_by(|a, b| {
        (a.plan.prepared_at, &a.plan.transaction_id)
            .cmp(&(b.plan.prepared_at, &b.plan.transaction_id))
    });
    Ok(generations)
}

fn committed_identity(
    generation: &CommittedGeneration,
    active: Option<&Operation>,
) -> Result<Option<Active>> {
    let path = generation.directory.join("identity.json");
    let identity: Option<Active> = if path.try_exists()? {
        Some(read(&path)?)
    } else {
        active
            .filter(|op| op.active.transaction_id == generation.plan.transaction_id)
            .map(|op| op.active.clone())
    };
    if identity.as_ref().is_some_and(|id| {
        id.schema_version != SCHEMA
            || id.game_root != generation.plan.game_root
            || id.transaction_id != generation.plan.transaction_id
    }) {
        return Err(error("invalid completed injection identity"));
    }
    Ok(identity)
}

fn committed_owners(
    generations: &[CommittedGeneration],
) -> Result<BTreeMap<PathBuf, (usize, &Change)>> {
    let mut owners = BTreeMap::new();
    for (index, generation) in generations.iter().enumerate() {
        for change in &generation.plan.files {
            let key = output_key(&safe_game_rel(&change.path)?);
            if !generation.restored.contains(&key) {
                owners.insert(key, (index, change));
            }
        }
    }
    Ok(owners)
}

/// Called under GameLock after validating the project's same-root recording,
/// before any new backup or transaction. A fresh/replaced DB cannot authorize
/// replay just because its row IDs or physical sources match: recovery plans
/// retain each run's pre-write bytes, not the pristine-backup provenance needed
/// by inject_revision. Never adopt an already translated tree as a new baseline.
pub(crate) fn refuse_unrecorded_direct_outputs(
    selection: &Path,
    recording: Option<&crate::database::InjectionRecording>,
) -> Result<()> {
    if let Some(path) = unrecorded_direct_output(selection, recording)? {
        // The backup is of the version before: restoring it would undo an update.
        if let Some(changed) = updated_injected_file(&root_for(selection)?)? {
            return Err(crate::extraction::injected_file_changed(&changed));
        }
        return Err(error(format!(
            "Direct re-injection refused: previously injected file {path:?} has no matching \
             recording with pristine-backup provenance in this project. To revise in place, \
             use the project DB that recorded this injection; otherwise restore the original \
             backup first (locust backups, then locust restore-backup <id>, with --dry-run to see \
             what it would replace, saved games included), or inject into a \
             fresh pristine game copy. No new output has been installed.",
        )));
    }
    Ok(())
}

/// Replace copies live source bytes and does not use Direct's verified-pristine
/// revision path. Even this project's own recording cannot authorize that copy:
/// stale source locators could silently produce a mixed-language generation.
/// Called under the source GameLock, before creating a backup or destination.
pub(crate) fn refuse_direct_copy_source(selection: &Path) -> Result<()> {
    if let Some(path) = unrecorded_direct_output(selection, None)? {
        // The backup is of the version before: restoring it would undo an update.
        if let Some(changed) = updated_injected_file(&root_for(selection)?)? {
            return Err(crate::extraction::injected_file_changed(&changed));
        }
        return Err(error(format!(
            "Replace copy refused: source file {path:?} is still owned by a Direct or \
             unknown-mode injection. Restore the original backup first (locust backups, \
             then locust restore-backup <id>, with --dry-run to see what it would replace, \
             saved games included), or use a fresh pristine game copy. \
             To revise in place, use Direct with the project DB that recorded the injection. \
             No new backup or output has been created.",
        )));
    }
    Ok(())
}

/// The lines of an added language would not match the translated scripts: the game
/// would show nothing of it. Called under GameLock, before the backup.
pub(crate) fn refuse_add_over_direct(selection: &Path) -> Result<()> {
    let root = root_for(selection)?;
    let generations = committed_generations_with(&root, true)?;
    let active = load(&root)?;
    for (index, change) in committed_owners(&generations)?.into_values() {
        let identity = committed_identity(&generations[index], active.as_ref())?;
        if identity.and_then(|id| id.mode) != Some(InjectionMode::Direct) {
            continue;
        }
        // The backup is of the version before: restoring it would undo an update.
        if let Some(changed) = updated_injected_file(&root)? {
            return Err(crate::extraction::injected_file_changed(&changed));
        }
        return Err(error(format!(
            "Add refused: game file {:?} holds the text of a Direct injection, and an added \
             language needs the original text. Restore the original backup first (locust backups, \
             then locust restore-backup <id>, with --dry-run to see what it would replace, \
             saved games included), or use a fresh pristine game copy. \
             No new backup or output has been created.",
            change.path
        )));
    }
    Ok(())
}

/// The languages with files that Add wrote and nothing replaced or undid.
pub(crate) fn added_languages(root: &Path) -> Result<BTreeSet<String>> {
    let root = root_for(root)?;
    let active = load(&root)?;
    let generations = committed_generations(&root)?;
    let mut languages = BTreeSet::new();
    for (index, _) in committed_owners(&generations)?.into_values() {
        let identity = committed_identity(&generations[index], active.as_ref())?;
        let added = identity.filter(|id| id.mode == Some(InjectionMode::Add));
        languages.extend(added.and_then(|id| id.language));
    }
    Ok(languages)
}

fn unrecorded_direct_output(
    selection: &Path,
    recording: Option<&crate::database::InjectionRecording>,
) -> Result<Option<String>> {
    let root = root_for(selection)?;
    let generations = committed_generations_with(&root, true)?;
    let owners = committed_owners(&generations)?;
    if owners.is_empty() {
        return Ok(None);
    }
    let active = load(&root)?;
    let identities = generations
        .iter()
        .map(|generation| committed_identity(generation, active.as_ref()))
        .collect::<Result<Vec<_>>>()?;
    let recorded: BTreeMap<_, _> = recording
        .filter(|record| {
            crate::database::paths_identical(&record.root, &root)
                && record.pristine_backup.is_some()
        })
        .into_iter()
        .flat_map(|record| &record.files)
        .map(|file| Ok((output_key(&safe_game_rel(&file.rel)?), file)))
        .collect::<Result<_>>()?;
    let selected_file = selection
        .is_file()
        .then(|| output_key(Path::new(selection.file_name().unwrap())));
    for (key, (index, change)) in owners {
        if selected_file.as_ref().is_some_and(|file| file != &key) {
            continue;
        }
        // Known Add outputs retain their existing flow. Legacy unknown-mode
        // evidence cannot prove that the selected tree is safe for a fresh DB.
        if identities[index].as_ref().and_then(|id| id.mode) == Some(InjectionMode::Add) {
            continue;
        }
        if recorded.get(&key).is_some_and(|file| {
            file.hash == change.result.sha256 && file.size == change.result.size
        }) {
            continue;
        }
        return Ok(Some(change.path.clone()));
    }
    Ok(None)
}

/// The latest injections of each file, oldest first, as long as each one started
/// from the result of the one before it.
fn output_chains(
    generations: &[CommittedGeneration],
) -> Result<BTreeMap<PathBuf, Vec<(usize, &Change)>>> {
    let mut chains: BTreeMap<PathBuf, Vec<(usize, &Change)>> = BTreeMap::new();
    for (index, generation) in generations.iter().enumerate() {
        for change in &generation.plan.files {
            let chain = chains
                .entry(output_key(&safe_game_rel(&change.path)?))
                .or_default();
            // Those in between were undone before this one started.
            while chain
                .last()
                .is_some_and(|(_, previous)| change.original.as_ref() != Some(&previous.result))
            {
                chain.pop();
            }
            chain.push((index, change));
        }
    }
    Ok(chains)
}

/// The content that each file had before the first of the injections that were
/// written one on top of the other, by `output_key`. New files are not in it.
pub(crate) fn contents_before_injection(root: &Path) -> Result<BTreeMap<PathBuf, (String, u64)>> {
    let generations = committed_generations(&root.canonicalize()?)?;
    let first = output_chains(&generations)?
        .into_iter()
        .filter_map(|(key, chain)| {
            let original = chain.first()?.1.original.as_ref()?;
            Some((key, (original.sha256.clone(), original.size)))
        });
    Ok(first.collect())
}

/// Undoing the last of several Direct injections puts back the result of an
/// earlier one, with the same original game behind it. Returns the recording with
/// the state of those files, and whether there are any. Any other content keeps
/// the recorded state, so the caller's check refuses it.
pub(crate) fn with_reinstated_direct_files(
    root: &Path,
    mut recording: crate::database::InjectionRecording,
) -> Result<(crate::database::InjectionRecording, bool)> {
    let root = root.canonicalize()?;
    let generations = committed_generations_with(&root, true)?;
    let owners = committed_owners(&generations)?;
    let chains = output_chains(&generations)?;
    let active = load(&root)?;
    let same_direct = |index: usize| -> Result<bool> {
        let identity = committed_identity(&generations[index], active.as_ref())?;
        Ok(identity.is_some_and(|id| {
            id.mode == Some(InjectionMode::Direct) && id.language == recording.lang
        }))
    };
    let mut reinstated = Vec::new();
    for (position, file) in recording.files.iter().enumerate() {
        let relative = safe_game_rel(&file.rel)?;
        let key = output_key(&relative);
        let (Some(chain), Some((owner, change))) = (chains.get(&key), owners.get(&key)) else {
            continue;
        };
        let Some((last, recorded)) = chain.last() else {
            continue;
        };
        if last == owner
            || !chain.iter().any(|(index, _)| index == owner)
            || recorded.result.sha256 != file.hash
            || recorded.result.size != file.size
            || !same_direct(*owner)?
            || !same_direct(*last)?
        {
            continue;
        }
        ensure_no_links(&root, &relative)?;
        let live = sha256_file(&root.join(&relative));
        if live.is_ok_and(|(hash, size)| hash == change.result.sha256 && size == change.result.size)
        {
            reinstated.push((position, change.result.clone()));
        }
    }
    let changed = !reinstated.is_empty();
    for (position, result) in reinstated {
        recording.files[position].hash = result.sha256;
        recording.files[position].size = result.size;
    }
    Ok((recording, changed))
}

/// Reconcile only completed Direct outputs explicitly retired by backup restore.
/// A restored marker alone is insufficient: bind it to the saved output and
/// verify the live pre-injection bytes (or absence for a generated file): those
/// before the latest injection, or before the first of the injections that were
/// written one on top of the other, whose backup is the untouched game. Called
/// under GameLock before Direct creates its backup or recovery metadata.
pub(crate) fn verified_reverted_direct_files(
    root: &Path,
    recording: &crate::database::InjectionRecording,
) -> Result<BTreeSet<PathBuf>> {
    let root = root.canonicalize()?;
    let generations = committed_generations_with(&root, true)?;
    let owners = committed_owners(&generations)?;
    let chains = output_chains(&generations)?;
    let mut reverted = BTreeSet::new();
    for file in &recording.files {
        let relative = safe_game_rel(&file.rel)?;
        let key = output_key(&relative);
        let chain = chains.get(&key).map(Vec::as_slice).unwrap_or_default();
        let (Some((_, first)), Some((index, change))) = (chain.first(), chain.last()) else {
            continue;
        };
        let generation = &generations[*index];
        if owners.contains_key(&key)
            || !generation.restored.contains(&key)
            || change.result.sha256 != file.hash
            || change.result.size != file.size
        {
            continue;
        }
        let Some(identity) = committed_identity(generation, None)? else {
            continue;
        };
        // Direct or Add: not an injection of an older version, whose mode is unknown.
        if identity.mode.is_none() || identity.language != recording.lang {
            continue;
        }
        ensure_no_links(&root, &relative)?;
        let current = root.join(&relative);
        let is_live = |original: &Option<Fingerprint>| match original {
            Some(original) => sha256_file(&current)
                .is_ok_and(|(hash, size)| hash == original.sha256 && size == original.size),
            None => matches!(
                fs::symlink_metadata(&current),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound
            ),
        };
        if is_live(&change.original) || is_live(&first.original) {
            reverted.insert(key);
        }
    }
    Ok(reverted)
}

/// Evidence that the game `recording` describes is now in this folder: the
/// folder's injection history wrote one of the recorded files, and every one of
/// them still has the recorded bytes. Read-only, like the check below.
pub(crate) fn holds_recorded_injection(
    selection: &Path,
    recording: &crate::database::InjectionRecording,
) -> Result<bool> {
    let root = root_for(selection)?;
    let mut recorded = BTreeMap::new();
    for file in &recording.files {
        recorded.insert(output_key(&safe_game_rel(&file.rel)?), file);
    }
    let mut written_here = false;
    for generation in committed_generations(&root)? {
        for change in &generation.plan.files {
            written_here |= recorded
                .get(&output_key(&safe_game_rel(&change.path)?))
                .is_some_and(|file| {
                    file.hash == change.result.sha256 && file.size == change.result.size
                });
        }
    }
    Ok(written_here
        && recording
            .files
            .iter()
            .all(|file| crate::extraction::verify_recorded_injection_member(&root, file).is_ok()))
}

/// A file of the game that still has the bytes that an injection wrote over its
/// text, by the folder's own history. Without one, by the recordings of the project:
/// they do not tell files that Add created, so only those with text count.
pub(crate) fn injected_file_in_place(
    selection: &Path,
    recordings: &[crate::database::InjectionRecording],
    has_text: impl Fn(&Path) -> bool,
) -> Result<Option<String>> {
    let root = root_for(selection)?;
    if store_root(&root)?.is_none() {
        let mut files = recordings.iter().flat_map(|recording| &recording.files);
        let in_place = files.find(|file| {
            has_text(Path::new(&file.rel))
                && crate::extraction::verify_recorded_injection_member(&root, file).is_ok()
        });
        return Ok(in_place.map(|file| file.rel.clone()));
    }
    let active = load(&root)?;
    let generations = committed_generations(&root)?;
    let identities = generations
        .iter()
        .map(|generation| committed_identity(generation, active.as_ref()))
        .collect::<Result<Vec<_>>>()?;
    for (index, change) in committed_owners(&generations)?.into_values() {
        if identities[index].as_ref().and_then(|id| id.mode) == Some(InjectionMode::Add) {
            continue;
        }
        let live = inspect_target(&root, &change.path)?;
        if live.is_some_and(|live| {
            live.sha256 == change.result.sha256 && live.size == change.result.size
        }) {
            return Ok(Some(change.path.clone()));
        }
    }
    Ok(None)
}

/// The files that the game did not have before Locust added a language to it.
pub fn added_language_files(selection: &Path) -> Result<BTreeSet<PathBuf>> {
    let root = root_for(selection)?;
    let active = load(&root)?;
    let mut added = BTreeSet::new();
    for generation in committed_generations(&root)? {
        let identity = committed_identity(&generation, active.as_ref())?;
        if identity.and_then(|id| id.mode) != Some(InjectionMode::Add) {
            continue;
        }
        for change in &generation.plan.files {
            let relative = safe_game_rel(&change.path)?;
            if change.original.is_none() && !generation.restored.contains(&output_key(&relative)) {
                added.insert(root.join(relative));
            }
        }
    }
    Ok(added)
}

/// A file with a Direct translation that now has contents from outside of Locust.
fn updated_injected_file(root: &Path) -> Result<Option<String>> {
    let active = load(root)?;
    let generations = committed_generations(root)?;
    let known = known_contents(root)?;
    for (key, (index, change)) in committed_owners(&generations)? {
        let identity = committed_identity(&generations[index], active.as_ref())?;
        if identity.and_then(|id| id.mode) == Some(InjectionMode::Add) {
            continue;
        }
        let ours = inspect_target(root, &change.path)?
            .is_some_and(|live| known[&key].contains(&(live.sha256, live.size)));
        if !ours {
            return Ok(Some(change.path.clone()));
        }
    }
    Ok(None)
}

/// The contents that hold translated text in place of the game's own, also when a
/// language was registered over them. Undoing the last injection may leave one.
fn translated_contents(
    generations: &[CommittedGeneration],
    identities: &[Option<Active>],
    registrations: &[CommittedGeneration],
) -> Result<Contents> {
    let mut writes = Vec::new();
    for (generation, identity) in generations.iter().zip(identities) {
        let added = identity.as_ref().and_then(|id| id.mode) == Some(InjectionMode::Add);
        writes.push((&generation.plan, !added));
    }
    writes.extend(
        registrations
            .iter()
            .map(|operation| (&operation.plan, false)),
    );
    writes.sort_by_key(|(plan, _)| plan.prepared_at);
    let (mut translated, mut originals) = (Contents::new(), Contents::new());
    for (plan, translates) in writes {
        for change in &plan.files {
            let key = output_key(&safe_game_rel(&change.path)?);
            let translated = translated.entry(key.clone()).or_default();
            let originals = originals.entry(key).or_default();
            let mut over_translation = false;
            if let Some(original) = &change.original {
                let content = (original.sha256.clone(), original.size);
                over_translation = translated.contains(&content);
                if !over_translation {
                    originals.insert(content);
                }
            }
            let result = (change.result.sha256.clone(), change.result.size);
            if (translates || over_translation) && !originals.contains(&result) {
                translated.insert(result);
            }
        }
    }
    Ok(translated)
}

/// The operations that registered a language in the menu of the game.
fn language_registrations(
    root: &Path,
    active: Option<&Operation>,
) -> Result<Vec<CommittedGeneration>> {
    let mut registrations = generations_in(root, false, Phase::FilesCompleted)?;
    registrations.retain(|operation| {
        committed_identity(operation, active)
            .is_ok_and(|identity| identity.is_some_and(|id| id.format == "register-language"))
    });
    Ok(registrations)
}

/// Prove the entire recording union against current committed ownership, not
/// status labels. No pristine-backup bytes are needed to resume saved DB rows.
/// Read-only and lock-free here: advisory callers may race; confirmation must
/// call this again while retaining the source lock.
/// `translated_files` are those that the project has a translation for.
pub(crate) fn verify_saved_direct_recordings(
    selection: &Path,
    recordings: &[crate::database::InjectionRecording],
    translated_files: &[PathBuf],
) -> Result<Option<String>> {
    let root = root_for(selection)?;
    let active = load(&root)?;
    if active
        .as_ref()
        .is_some_and(|op| op.phase.pending().is_some())
    {
        return Err(error(
            "unfinished injection; recover before resuming this project",
        ));
    }
    let generations = committed_generations_with(&root, true)?;
    let identities = generations
        .iter()
        .map(|generation| committed_identity(generation, active.as_ref()))
        .collect::<Result<Vec<_>>>()?;
    let mut owners = committed_owners(&generations)?;
    // Files that Add created are next to the game's own, whose text is untouched.
    let chains = output_chains(&generations)?;
    let mut created_by_add = BTreeSet::new();
    owners.retain(|key, (index, _)| {
        let by_add = |index: usize| {
            identities[index].as_ref().and_then(|id| id.mode) == Some(InjectionMode::Add)
        };
        let added = by_add(*index)
            && chains.get(key).is_some_and(|chain| {
                chain.iter().all(|(index, _)| by_add(*index))
                    && chain
                        .first()
                        .is_some_and(|(_, first)| first.original.is_none())
            });
        if added {
            created_by_add.insert(key.clone());
        }
        !added
    });
    let registrations = language_registrations(&root, active.as_ref())?;
    let translated = translated_contents(&generations, &identities, &registrations)?;
    let has_translation = |key: &PathBuf, live: &Fingerprint| {
        translated
            .get(key)
            .is_some_and(|contents| contents.contains(&(live.sha256.clone(), live.size)))
    };
    // A language registered in the original of a file changes its menu, not its text.
    let mut not_translated = created_by_add;
    for change in registrations.iter().flat_map(|done| &done.plan.files) {
        let key = output_key(&safe_game_rel(&change.path)?);
        let Some(live) = inspect_target(&root, &change.path)? else {
            continue;
        };
        let content = |file: &Fingerprint| (file.sha256.clone(), file.size);
        let written = content(&live) == content(&change.result)
            || change.original.as_ref().map(content) == Some(content(&live));
        if written && !owners.contains_key(&key) && !has_translation(&key, &live) {
            not_translated.insert(key);
        }
    }
    // A translated copy has its own folder, and says nothing about this one, unless
    // its files are here, as in a copy of the folder without its history. One file
    // with translated text is enough. Another can be equal in both folders.
    let translated_files: Vec<_> = translated_files.iter().map(|f| output_key(f)).collect();
    let has_translated_text = |rel: &Path| {
        let rel = output_key(rel);
        let mut files = translated_files.iter();
        files.any(|file| file.ancestors().any(|path| path.ends_with(&rel)))
    };
    let mut in_this_game = Vec::new();
    for recording in recordings {
        if !crate::database::paths_identical(&recording.root, &root) {
            let mut all = !recording.files.is_empty();
            let mut translated = false;
            for file in &recording.files {
                let rel = Path::new(&file.rel);
                let same_size = safe_stored_rel(&file.rel)
                    .and_then(|rel| Ok(std::fs::metadata(root.join(rel))?.len()))
                    .is_ok_and(|size| size == file.size);
                // An injection into this folder can write the same as the one into the copy.
                let has_text = same_size
                    && !owners.get(&output_key(rel)).is_some_and(|(_, change)| {
                        change.result.sha256 == file.hash && change.result.size == file.size
                    })
                    && has_translated_text(rel);
                // Reading a large file for nothing takes long.
                let in_place = same_size
                    && (all || has_text)
                    && crate::extraction::verify_recorded_injection_member(&root, file).is_ok();
                translated |= in_place && has_text;
                all &= in_place;
                if translated {
                    break;
                }
            }
            if translated || all {
                return Err(error(
                    "saved injection recording belongs to a different game root",
                ));
            }
            continue;
        }
        // As in the next Direct injection: another folder, and injections undone.
        if crate::extraction::folder_was_replaced(selection, &root, recording)? {
            continue;
        }
        let (mut recording, _) = with_reinstated_direct_files(&root, recording.clone())?;
        let undone = verified_reverted_direct_files(&root, &recording)?;
        let mut files = Vec::new();
        for file in recording.files {
            let key = output_key(&safe_game_rel(&file.rel)?);
            // The state before the last injection may be an earlier translation.
            let original = undone.contains(&key)
                && !inspect_target(&root, &file.rel)?
                    .is_some_and(|live| has_translation(&key, &live));
            if !original && !not_translated.contains(&key) {
                files.push(file);
            }
        }
        recording.files = files;
        if !recording.files.is_empty() {
            in_this_game.push(recording);
        }
    }
    if owners.is_empty() && in_this_game.is_empty() {
        return Ok(None);
    }
    // Undated or simultaneous competing writers cannot prove which generation
    // owns the bytes; UUID ordering is not approval. Scan once, not per member.
    let mut written_at = BTreeMap::new();
    for generation in &generations {
        for change in &generation.plan.files {
            let key = output_key(&safe_game_rel(&change.path)?);
            if !generation.restored.contains(&key) {
                if let Some(previous) = written_at.insert(key, generation.plan.prepared_at) {
                    if previous.is_none()
                        || generation.plan.prepared_at.is_none()
                        || previous == generation.plan.prepared_at
                    {
                        return Err(error("ambiguous committed injection ownership"));
                    }
                }
            }
        }
    }
    let mut seen = BTreeSet::new();
    let mut format = None;
    for recording in &in_this_game {
        crate::extraction::refuse_incompatible_direct_scope(selection, recording)?;
        for file in &recording.files {
            let key = output_key(&safe_game_rel(&file.rel)?);
            if !seen.insert(key.clone()) {
                return Err(error("duplicate or ambiguous saved injection member"));
            }
            let (index, change) = owners
                .get(&key)
                .ok_or_else(|| error("saved injection member has no current committed owner"))?;
            let identity = identities[*index]
                .as_ref()
                .ok_or_else(|| error("saved injection member has unknown injection mode"))?;
            if identity.mode != Some(InjectionMode::Direct)
                || identity.language != recording.lang
                || change.result.sha256 != file.hash
                || change.result.size != file.size
                || format.as_ref().is_some_and(|fid| fid != &identity.format)
            {
                return Err(error("saved injection member does not match committed Direct mode/format/language/hash/size"));
            }
            format.get_or_insert_with(|| identity.format.clone());
            crate::extraction::verify_recorded_injection_member(&root, file)?;
        }
    }
    if seen.len() != owners.len() || format.is_none() {
        return Err(error(
            "current injection ownership is not fully covered by the saved project",
        ));
    }
    Ok(format)
}

/// Complements ZIP status without changing its enum or claiming an unfinished
/// injection is an original game. Older generations may lack language and time.
pub fn game_status(game_path: &Path) -> Result<GameInjectionStatus> {
    let root = root_for(game_path)?;
    let active = load(&root)?;
    let generations = committed_generations(&root)?;
    // A later committed writer supersedes earlier evidence for the same path.
    // Restoring that later generation exposes the earlier generation again.
    let owners = committed_owners(&generations)?;
    let mut injections = Vec::new();
    for (index, generation) in generations.iter().enumerate() {
        let changed_files = owners.values().filter(|(owner, _)| *owner == index).count();
        if changed_files == 0 {
            continue;
        }
        let identity = committed_identity(generation, active.as_ref())?;
        // Old plans cannot distinguish Direct creating a file from Add updating
        // one. Preserve the evidence without inventing a selected mode.
        let mode = identity.as_ref().and_then(|id| id.mode);
        let time_path = generation.directory.join("applied-at.json");
        let applied_at = if time_path.try_exists()? {
            Some(read(&time_path)?)
        } else {
            generation.plan.prepared_at
        };
        injections.push(AppliedInjection {
            transaction_id: generation.plan.transaction_id.clone(),
            mode,
            language: identity.and_then(|id| id.language),
            applied_at,
            changed_files,
        });
    }
    Ok(GameInjectionStatus {
        injections,
        injection_pending: active.is_some_and(|op| op.phase.pending().is_some()),
    })
}

/// Whether the backup recorded for a translation is still there and has the files of
/// the game as they were before any injection. The backup of a second language
/// contains what the first one added, so its hashes would not fit a clean game.
pub fn has_original_backup(
    recording: &crate::database::InjectionRecording,
    fallback_store: &BackupManager,
) -> bool {
    let check = || -> Result<bool> {
        let Some(backup) = &recording.pristine_backup else {
            return Ok(false);
        };
        let recorded_store = backup
            .storage_root
            .as_ref()
            .map(|root| BackupManager::new(crate::backup::recorded_backup_root(root)));
        let store = recorded_store.as_ref().unwrap_or(fallback_store);
        let backups = store.list_backups()?;
        let Some(entry) = backups.iter().find(|entry| entry.id == backup.id) else {
            return Ok(false);
        };
        let files: BTreeSet<_> = recording
            .files
            .iter()
            .map(|file| output_key(Path::new(&file.rel)))
            .collect();
        let root = root_for(&backup.source_path)?;
        let mut operations = committed_generations(&root)?;
        operations.extend(generations_in(&root, false, Phase::FilesCompleted)?);
        Ok(!operations
            .iter()
            .filter(|operation| {
                operation
                    .plan
                    .prepared_at
                    .is_none_or(|time| time < entry.created_at)
            })
            .any(|operation| {
                operation.plan.files.iter().any(|change| {
                    let key = output_key(Path::new(&change.path));
                    files.contains(&key) && !operation.restored.contains(&key)
                })
            }))
    };
    check().unwrap_or(false)
}

/// Check the files recorded for one added language. Adding or registering another
/// language, often from another project, rewrites the files that all of them share,
/// such as the list of languages. That content is Locust's too; any other is refused.
/// Returns the files that changed in that way.
pub(crate) fn verify_recorded_add_files<'a>(
    root: &Path,
    language: Option<&str>,
    files: impl Iterator<Item = &'a crate::database::RecordedFile>,
) -> Result<Vec<String>> {
    let changed: Vec<_> = files
        .filter_map(|file| {
            crate::extraction::verify_recorded_injection_member(root, file)
                .err()
                .map(|cause| (file, cause))
        })
        .collect();
    if changed.is_empty() {
        return Ok(Vec::new());
    }
    let root = root.canonicalize()?;
    let active = load(&root)?;
    let generations = committed_generations(&root)?;
    let owners = committed_owners(&generations)?;
    let registrations = language_registrations(&root, active.as_ref())?;
    let mut accepted = Vec::new();
    for (file, cause) in changed {
        let relative = safe_game_rel(&file.rel)?;
        ensure_no_links(&root, &relative)?;
        let key = output_key(&relative);
        let Ok((sha256, size)) = sha256_file(&root.join(&relative)) else {
            return Err(cause);
        };
        let is_live =
            |change: &Change| change.result.sha256 == sha256 && change.result.size == size;
        let registered = registrations
            .iter()
            .flat_map(|operation| &operation.plan.files)
            .any(|change| output_key(Path::new(&change.path)) == key && is_live(change));
        let added = match owners.get(&key) {
            Some((index, change)) if is_live(change) => {
                committed_identity(&generations[*index], active.as_ref())?.is_some_and(|id| {
                    id.mode == Some(InjectionMode::Add) && id.language.as_deref() != language
                })
            }
            _ => false,
        };
        if !registered && !added {
            return Err(cause);
        }
        accepted.push(file.rel.clone());
    }
    Ok(accepted)
}

/// Match a project recording to committed Add evidence for this exact root and
/// language. A later Direct generation wins even if its union retains Add files.
pub fn add_recording_under_lock(
    lock: &GameLock,
    db: &crate::database::Database,
    language: &str,
) -> Result<Option<crate::database::InjectionRecording>> {
    ensure_no_pending_under_lock(lock)?;
    Ok(matching_add_recording(lock.root(), db, language)?.map(|(recording, _)| recording))
}

/// Internal transaction callers already hold the root lock before preparing a backup.
/// Also names the recorded files that another language changed since.
pub(crate) fn matching_add_recording(
    root: &Path,
    db: &crate::database::Database,
    language: &str,
) -> Result<Option<(crate::database::InjectionRecording, Vec<String>)>> {
    let Some(recording) = db.get_injection(Some(language))? else {
        return Ok(None);
    };
    if !crate::database::paths_identical(&recording.root, root) {
        return Ok(None);
    }
    let active = load(root)?;
    for generation in committed_generations(root)?.iter().rev() {
        let Some(identity) = committed_identity(generation, active.as_ref())? else {
            continue;
        };
        if identity.language.as_deref() != Some(language) {
            continue;
        }
        if identity.mode != Some(InjectionMode::Add) {
            return Ok(None);
        }
        let matches = generation.plan.files.iter().any(|change| {
            !generation
                .restored
                .contains(&output_key(Path::new(&change.path)))
                && recording.files.iter().any(|file| {
                    file.rel == change.path
                        && file.hash == change.result.sha256
                        && file.size == change.result.size
                })
        });
        if !matches {
            continue;
        }
        let changed = verify_recorded_add_files(root, Some(language), recording.files.iter())?;
        return Ok(Some((recording, changed)));
    }
    Ok(None)
}

/// Record only paths actually restored/deleted by a successful backup restore.
/// Preserve history, older injections, and any edited Add outputs that were kept.
/// Compare committed output hashes to the verified backup inventory; this also
/// reactivates older translations when restoring a backup which contains them.
/// Never reactivate a dated generation created after that backup.
pub(crate) fn record_backup_restore(
    lock: &GameLock,
    since: chrono::DateTime<chrono::Utc>,
    restored_files: &BTreeMap<PathBuf, Option<(String, u64)>>,
) -> Result<()> {
    for mut generation in committed_generations(lock.root())? {
        for change in &generation.plan.files {
            let key = output_key(&safe_game_rel(&change.path)?);
            let Some(restored) = restored_files.get(&key) else {
                continue;
            };
            let existed = generation.plan.prepared_at.is_none_or(|time| time <= since);
            let reinstated = existed
                && restored.as_ref().is_some_and(|(hash, size)| {
                    *hash == change.result.sha256 && *size == change.result.size
                });
            if reinstated {
                generation.restored.remove(&key);
            } else {
                generation.restored.insert(key);
            }
        }
        publish(
            lock.root(),
            &generation.directory.join("restored.json"),
            &generation.restored,
        )?;
    }
    Ok(())
}

fn safe_game_rel(raw: &str) -> Result<PathBuf> {
    let rel = safe_stored_rel(raw)?;
    let canonical = rel.to_string_lossy().replace('\\', "/");
    if canonical != raw
        || raw.chars().any(char::is_control)
        || rel.components().next().is_some_and(|c| {
            c.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(STORE_DIR)
        })
    {
        return Err(error(format!("invalid injection recovery path: {raw}")));
    }
    Ok(rel)
}

fn valid_hash(value: &Fingerprint) -> bool {
    value.sha256.len() == 64
        && value
            .sha256
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

fn inspect_target(root: &Path, path: &str) -> Result<Option<Fingerprint>> {
    let rel = safe_game_rel(path)?;
    ensure_no_links(root, &rel)?;
    match fs::symlink_metadata(root.join(&rel)) {
        Ok(meta) if meta.is_file() => fingerprint(&root.join(rel)).map(Some),
        Ok(_) => Err(error(format!(
            "injection target is not a regular file: {path}"
        ))),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(e.into()),
    }
}

/// The check of [`rename_when_free_if`]: the game file is still the one that was inspected.
fn still(root: &Path, path: &str, expected: &Option<Fingerprint>) -> std::io::Result<()> {
    match inspect_target(root, path) {
        Ok(now) if now == *expected => Ok(()),
        Ok(_) => Err(std::io::Error::other(format!(
            "game file changed while another program was using it: {path}"
        ))),
        Err(LocustError::IoError(error)) => Err(error),
        Err(error) => Err(std::io::Error::other(error.to_string())),
    }
}

impl Operation {
    fn set_phase(&mut self, phase: Phase) -> Result<()> {
        publish(&self.root, &self.directory.join("phase.json"), &phase)?;
        self.phase = phase;
        Ok(())
    }
    fn plan(&self) -> Result<Plan> {
        let plan: Plan = read(&self.directory.join("plan.json"))?;
        if plan.schema_version != SCHEMA
            || plan.transaction_id != self.active.transaction_id
            || plan.game_root != self.active.game_root
            || plan.files.len() > MAX_FILES
        {
            return Err(error("invalid injection plan version/identity/root/size"));
        }
        let mut seen = BTreeSet::new();
        for (index, change) in plan.files.iter().enumerate() {
            let rel = safe_game_rel(&change.path)?;
            if !seen.insert(output_key(&rel))
                || !valid_hash(&change.result)
                || change.original.as_ref().is_some_and(|v| !valid_hash(v))
            {
                return Err(error("invalid or duplicate injection plan file"));
            }
            ensure_no_links(&self.root, &rel)?;
            if let Some(original) = &change.original {
                let rel = Path::new("originals").join(index.to_string());
                ensure_no_links(&self.directory, &rel)?;
                if fingerprint(&self.directory.join(rel))? != *original {
                    return Err(error(format!(
                        "injection backup hash/size mismatch: {}",
                        change.path
                    )));
                }
            }
        }
        let mut seen_dirs = BTreeSet::new();
        for dir in &plan.created_dirs {
            let rel = safe_game_rel(dir)?;
            let key = output_key(&rel);
            if seen.contains(&key) || !seen_dirs.insert(key) {
                return Err(error("invalid duplicate recovery directory"));
            }
            ensure_no_links(&self.root, &rel)?;
            match fs::symlink_metadata(self.root.join(rel)) {
                Ok(meta) if !meta.is_dir() => {
                    return Err(error(format!("recovery directory became a file: {dir}")))
                }
                Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Err(e.into()),
                _ => {}
            }
        }
        Ok(plan)
    }
}

fn conflicts(root: &Path, plan: &Plan) -> Result<Vec<RecoveryConflict>> {
    let current = plan
        .files
        .iter()
        .map(|change| inspect_target(root, &change.path))
        .collect::<Result<Vec<_>>>()?;
    Ok(conflicts_from_snapshot(plan, &current))
}

fn conflicts_from_snapshot(plan: &Plan, current: &[Option<Fingerprint>]) -> Vec<RecoveryConflict> {
    let mut conflicts = Vec::new();
    for (change, current) in plan.files.iter().zip(current) {
        if current.is_some()
            && current != &change.original
            && current.as_ref() != Some(&change.result)
        {
            conflicts.push(RecoveryConflict { path: change.path.clone(), reason: "current hash/size matches neither the original nor this injection; explicit force must preserve these bytes before recovery".into() });
        }
    }
    conflicts
}

pub fn status(game_path: &Path) -> Result<InjectionStatus> {
    let lock = GameLock::acquire(&root_for(game_path)?)?;
    let root = lock.root();
    let pending = match load(root)? {
        Some(operation) => match operation.phase.pending() {
            Some(phase) => {
                let (changed_files, conflicts) = if phase == InjectionPhase::Preparing {
                    (0, Vec::new())
                } else {
                    let plan = operation.plan()?;
                    (plan.files.len(), conflicts(root, &plan)?)
                };
                Some(PendingInjection {
                    transaction_id: operation.active.transaction_id,
                    phase,
                    format: operation.active.format,
                    language: operation.active.language,
                    changed_files,
                    backup_path: operation.directory.join("originals"),
                    conflicts,
                })
            }
            None => None,
        },
        None => None,
    };
    Ok(InjectionStatus {
        game_root: root.to_owned(),
        pending,
        applied: game_status(root)?.injections,
    })
}

/// The folders where Locust keeps its own copies of game files.
fn is_recovery_data(root: &Path, entry: &walkdir::DirEntry) -> bool {
    let name = entry.file_name().to_string_lossy();
    entry.path().parent() == Some(root)
        && (name.eq_ignore_ascii_case(".locust") || name.eq_ignore_ascii_case(STORE_DIR))
}

/// Bytes of the files that [`inventory`] will read, without reading them.
pub(crate) fn size_of(root: &Path, selection: &Path) -> u64 {
    walkdir::WalkDir::new(selection)
        .follow_links(false)
        .into_iter()
        .filter_entry(|entry| !is_recovery_data(root, entry))
        .filter_map(|entry| entry.ok()?.metadata().ok())
        .filter(fs::Metadata::is_file)
        .map(|file| file.len())
        .sum()
}

/// The plugin works on a private copy next to the game, on the same disk.
fn ensure_space_for_work(root: &Path, bytes: u64) -> Result<()> {
    let place = format!(
        "a working copy of the game in \"{}\"",
        display_path(root).display()
    );
    crate::patch::diskspace::ensure_room(root, bytes, &place)
}

fn inventory(root: &Path, selection: &Path, skip_recovery: bool) -> Result<Inventory> {
    let mut result = Inventory::default();
    let mut files = Vec::new();
    let mut bytes = 0u64;
    for item in walkdir::WalkDir::new(selection)
        .follow_links(false)
        .into_iter()
        .filter_entry(|e| !(skip_recovery && is_recovery_data(root, e)))
    {
        let item = item.map_err(|e| error(e.to_string()))?;
        let relative = item
            .path()
            .strip_prefix(root)
            .map_err(|e| error(e.to_string()))?;
        if relative.as_os_str().is_empty() {
            continue;
        }
        let key = relative
            .to_str()
            .ok_or_else(|| error(crate::backup::unreadable_name(relative)))?
            .replace('\\', "/");
        let rel = safe_game_rel(&key)?;
        ensure_no_links(root, &rel)?;
        if item.file_type().is_file() {
            let size = item.metadata().map_err(|e| error(e.to_string()))?.len();
            bytes = bytes.saturating_add(size);
            files.push((key, rel));
        } else if item.file_type().is_dir() {
            result.dirs.insert(key);
        } else {
            return Err(error(format!(
                "unsupported injection file type: {}",
                item.path().display()
            )));
        }
        if files.len() + result.dirs.len() > MAX_FILES {
            return Err(error("injection inventory exceeds file limit"));
        }
    }
    let workers = file_worker_count(files.len(), bytes);
    let prints = bounded_file_work(&files, workers, |(_, rel)| {
        // Again, directly before the file is opened.
        ensure_no_links(root, rel)?;
        fingerprint(&root.join(rel))
    })?;
    result.files = files
        .into_iter()
        .zip(prints)
        .map(|((key, _), print)| (key, print))
        .collect();
    Ok(result)
}

fn copy_verified(source: &Path, dest: &Path, expected: &Fingerprint) -> Result<()> {
    copy_checked(source, dest, expected, true)
}

/// `durable` when the copy must survive a power cut.
fn copy_checked(source: &Path, dest: &Path, expected: &Fingerprint, durable: bool) -> Result<()> {
    let mut output = File::create_new(dest)?;
    progress::copy(&mut File::open(source)?, &mut output)?;
    if durable {
        output.sync_all()?;
    }
    drop(output);
    fs::set_permissions(dest, fs::metadata(source)?.permissions())?;
    if fingerprint(dest)? != *expected {
        return Err(error(format!(
            "file changed or copy failed verification: {}",
            source.display()
        )));
    }
    Ok(())
}

/// Take a changed file out of the working copy. A second copy would need the size
/// of the archive once more.
fn take_result(source: &Path, dest: &Path, expected: &Fingerprint) -> Result<()> {
    let moved = fs::OpenOptions::new()
        .write(true)
        .open(source)
        .and_then(|file| file.sync_all())
        .and_then(|()| fs::rename(source, dest));
    match moved {
        Ok(()) => Ok(()),
        // Read-only, or in use.
        Err(_) => copy_verified(source, dest, expected),
    }
}

// Only files named in a durable inventory, with exactly matching bytes, are
// removed. New/edited unknown children stay for diagnosis. Never follow links.
fn cleanup_inventory(root: &Path, inventory: &Inventory) -> Result<()> {
    for (raw, expected) in &inventory.files {
        let rel = safe_game_rel(raw)?;
        ensure_no_links(root, &rel)?;
        let path = root.join(rel);
        if path.is_file() && fingerprint(&path)? == *expected {
            fs::remove_file(path)?;
        }
    }
    let mut dirs: Vec<_> = inventory.dirs.iter().collect();
    dirs.sort_by_key(|s| std::cmp::Reverse(s.matches('/').count()));
    for raw in dirs {
        let rel = safe_game_rel(raw)?;
        ensure_no_links(root, &rel)?;
        let _ = fs::remove_dir(root.join(rel));
    }
    let _ = fs::remove_dir(root);
    Ok(())
}

fn cleanup_known_work(operation: &Operation) -> Result<()> {
    let path = operation.directory.join("work-inventory.json");
    if !path.try_exists()? {
        return Ok(());
    }
    let inventory: Inventory = read(&path)?;
    ensure_no_links(&operation.directory, Path::new("work"))?;
    if operation.directory.join("work").is_dir() {
        cleanup_inventory(&operation.directory.join("work"), &inventory)?;
    }
    Ok(())
}

/// Remove the private copies of an operation that is not pending: the working copy
/// of the game, also when it is incomplete, and the outputs that were not installed.
/// The originals are only useless when nothing was installed.
fn remove_private_copies(directory: &Path, phase: &Phase) -> Result<()> {
    if phase.pending().is_some() {
        return Err(error("the injection is unfinished"));
    }
    let originals = (*phase == Phase::Aborted).then_some("originals");
    for name in ["work", "results"].into_iter().chain(originals) {
        ensure_no_links(directory, Path::new(name))?;
        let path = directory.join(name);
        if path.try_exists()? {
            // Links inside are removed, not followed.
            fs::remove_dir_all(path)?;
        }
    }
    Ok(())
}

fn cleanup_work(operation: &Operation) -> Result<()> {
    remove_private_copies(&operation.directory, &operation.phase)
}

/// The reason of a failure says more than one of ending the operation.
fn give_up(
    operation: &mut Operation,
    untracked: bool,
    hook: &mut impl FnMut(Step) -> Result<()>,
    reason: LocustError,
) -> LocustError {
    match abort(operation, untracked, hook) {
        Ok(Err(e)) => tracing::warn!("copies of the injection stay: {e}"),
        Err(e) => tracing::warn!("the injection stays unfinished: {e}"),
        Ok(Ok(())) => {}
    }
    reason
}

/// End an operation that installed nothing. The inner result is of the cleanup.
/// `untracked`: the plugin left files that nobody expected, which stay.
fn abort(
    operation: &mut Operation,
    untracked: bool,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<Result<()>> {
    let directory = operation.directory.clone();
    let mut publish = |operation: &mut Operation| {
        hook(Step::Aborting)?;
        operation.set_phase(Phase::Aborted)
    };
    if publish(operation).is_err() {
        // A full disk has no room for the new phase before the copies are gone.
        let _ = if untracked {
            cleanup_known_work(operation)
        } else {
            remove_private_copies(&directory, &Phase::Aborted)
        };
        publish(operation)?;
    }
    Ok(if untracked {
        cleanup_known_work(operation)
    } else {
        cleanup_work(operation)
    })
}

/// Copies that could not be removed at the time, for example because a program was
/// still reading them. No operation is pending when this is called.
fn remove_earlier_copies(root: &Path) -> Result<()> {
    let relative = Path::new(STORE_DIR).join("operations");
    if !validate_store(root)? || !root.join(&relative).try_exists()? {
        return Ok(());
    }
    ensure_no_links(root, &relative)?;
    for entry in fs::read_dir(root.join(relative))? {
        let entry = entry?;
        let removed = history_phase(root, &entry).and_then(|phase| match phase {
            Some(phase) => remove_private_copies(&entry.path(), &phase),
            None => Ok(()),
        });
        if let Err(e) = removed {
            let operation = entry.path();
            tracing::warn!("copies of an earlier injection stay in {operation:?}: {e}");
        }
    }
    // What an injection replaced is often the output of the one before. Each
    // correction of a translation would keep another copy of a large archive.
    let mut outputs = BTreeSet::new();
    for generation in committed_generations(root)? {
        // Histories of older versions have no dates, so their order is not known.
        if generation.plan.prepared_at.is_none() {
            continue;
        }
        for (index, change) in generation.plan.files.iter().enumerate() {
            let key = output_key(&safe_game_rel(&change.path)?);
            if let Some(original) = &change.original {
                if outputs.contains(&(key, original.sha256.clone(), original.size)) {
                    if let Err(e) = remove_original(&generation.directory, index) {
                        let operation = &generation.directory;
                        tracing::warn!("a replaced output stays in {operation:?}: {e}");
                    }
                }
            }
        }
        for change in &generation.plan.files {
            let key = output_key(&safe_game_rel(&change.path)?);
            outputs.insert((key, change.result.sha256.clone(), change.result.size));
        }
    }
    Ok(())
}

fn remove_original(directory: &Path, index: usize) -> Result<()> {
    let relative = Path::new("originals").join(index.to_string());
    ensure_no_links(directory, &relative)?;
    match fs::remove_file(directory.join(relative)) {
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => Err(e.into()),
        _ => Ok(()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    StorePrepared,
    OperationCreated,
    OperationPrepared,
    OperationPublished,
    Preparing,
    OutputsPrepared,
    Aborting,
    PlanPublished,
    Installed(usize),
    FilesCommitted,
    Recorded,
    RecoverySnapshot,
    Restored(usize),
}

/// The backup callback runs under the real GameLock before any transaction
/// metadata is created. The plugin receives only its independent copy. The
/// record callback completes SQLite recording before the terminal marker.
#[cfg(test)]
pub(crate) fn run<B, T>(
    selection: &Path,
    format: &str,
    language: Option<&str>,
    backup: impl FnOnce() -> Result<B>,
    inject: impl FnOnce(&Path, &Path) -> Result<InjectionReport>,
    record: impl FnOnce(&InjectionReport) -> Result<T>,
) -> Result<(B, InjectionReport, T)> {
    run_with_hook(
        selection,
        format,
        language,
        backup,
        inject,
        record,
        &mut |_| Ok(()),
    )
}

#[cfg(test)]
fn run_with_hook<B, T>(
    selection: &Path,
    format: &str,
    language: Option<&str>,
    backup: impl FnOnce() -> Result<B>,
    inject: impl FnOnce(&Path, &Path) -> Result<InjectionReport>,
    record: impl FnOnce(&InjectionReport) -> Result<T>,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<(B, InjectionReport, T)> {
    run_with_backup_hook(
        selection,
        format,
        language,
        backup,
        |work, selected, _| inject(work, selected),
        (|report, _| record(report), |_, _, _| Ok(())),
        hook,
    )
}

/// Supplies the backup while the game lock is held so provenance can be committed
/// atomically with output hashes before completing the injection transaction.
/// `unchanged` runs only after successful completion/cleanup with an empty plan
/// and identical live inventory, while the same game lock is still held.
pub(crate) fn run_with_backup<B, T>(
    selection: &Path,
    format: &str,
    language: Option<&str>,
    backup: impl FnOnce() -> Result<B>,
    inject: impl FnOnce(&Path, &Path, &B) -> Result<InjectionReport>,
    record: impl FnOnce(&InjectionReport, &B) -> Result<T>,
    unchanged: impl FnOnce(&mut B, &mut InjectionReport, &T) -> Result<()>,
) -> Result<(B, InjectionReport, T)> {
    run_with_backup_hook(
        selection,
        format,
        language,
        backup,
        inject,
        (record, unchanged),
        &mut |_| Ok(()),
    )
}

fn run_with_backup_hook<B, T>(
    selection: &Path,
    format: &str,
    language: Option<&str>,
    backup: impl FnOnce() -> Result<B>,
    inject: impl FnOnce(&Path, &Path, &B) -> Result<InjectionReport>,
    callbacks: (
        impl FnOnce(&InjectionReport, &B) -> Result<T>,
        impl FnOnce(&mut B, &mut InjectionReport, &T) -> Result<()>,
    ),
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<(B, InjectionReport, T)> {
    run_with_mode_hook(
        selection,
        (format, language, InjectionMode::Direct),
        backup,
        inject,
        callbacks,
        hook,
    )
}

fn run_with_mode_hook<B, T>(
    selection: &Path,
    identity: (&str, Option<&str>, InjectionMode),
    backup: impl FnOnce() -> Result<B>,
    inject: impl FnOnce(&Path, &Path, &B) -> Result<InjectionReport>,
    callbacks: (
        impl FnOnce(&InjectionReport, &B) -> Result<T>,
        impl FnOnce(&mut B, &mut InjectionReport, &T) -> Result<()>,
    ),
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<(B, InjectionReport, T)> {
    let (record, unchanged) = callbacks;
    let (format, language, mode) = identity;
    let selected = selection.canonicalize()?;
    let lock = GameLock::acquire(&root_for(&selected)?)?;
    ensure_no_pending_under_lock(&lock)?;
    let root = lock.root();
    crate::extraction::refuse_unfinished_copy(root)?;
    ensure_no_links(root, Path::new(".locust"))?;
    if matches!(
        PatchStore::new(root).status()?,
        crate::patch::PatchStatus::Interrupted(_)
    ) {
        return Err(error(
            "an installed patch operation is unfinished; recover that patch before injecting",
        ));
    }
    if let Err(e) = remove_earlier_copies(root) {
        tracing::warn!("copies of earlier injections stay: {e}");
    }
    let game_bytes = size_of(root, &selected);
    ensure_space_for_work(root, game_bytes)?;
    let mut backup = backup()?;
    // The files are read, copied, and the copies are read.
    progress::step(progress::Step::Copy, game_bytes.saturating_mul(3));
    let before = inventory(root, &selected, true)?;
    // The backup can be on the same disk.
    let bytes = before.files.values().map(|file| file.size).sum();
    ensure_space_for_work(root, bytes)?;
    let (store, recorded_root) = initialize_store(root, hook)?;
    let id = uuid::Uuid::new_v4().to_string();
    let active = Active {
        mode: Some(mode),
        schema_version: SCHEMA,
        transaction_id: id,
        game_root: recorded_root,
        format: format.into(),
        language: language.map(str::to_owned),
    };
    let mut operation = initialize_operation(root, active, hook)?;
    publish(root, &store.join("active.json"), &operation.active)?;
    hook(Step::Preparing)?;
    let mut untracked = false;
    let prepared = prepare(
        &operation,
        &selected,
        &before,
        &mut untracked,
        |work, selected| inject(work, selected, &backup),
    );
    let (mut report, plan) = match progress::settle(prepared) {
        Ok(value) => value,
        Err(e) => {
            return Err(give_up(&mut operation, untracked, hook, e));
        }
    };
    hook(Step::OutputsPrepared)?;
    let empty_plan = plan.files.is_empty() && plan.created_dirs.is_empty();
    if empty_plan && inventory(root, &selected, true)? != before {
        let changed = error("game changed while staging an unchanged injection; no output installed and backup retained");
        return Err(give_up(&mut operation, false, hook, changed));
    }
    if let Err(refused) = check_before_install(&operation, &plan) {
        return Err(give_up(&mut operation, false, hook, refused));
    }
    if let Err(e) = operation.set_phase(Phase::Applying) {
        return Err(give_up(&mut operation, false, hook, e));
    }
    hook(Step::PlanPublished)?;
    let mut created_dirs: Vec<_> = plan.created_dirs.iter().collect();
    created_dirs.sort_by_key(|s| s.matches('/').count());
    for directory in created_dirs {
        let relative = safe_game_rel(directory)?;
        ensure_no_links(root, &relative)?;
        fs::create_dir(root.join(relative))?;
    }
    for (index, change) in plan.files.iter().enumerate() {
        if inspect_target(root, &change.path)? != change.original {
            return Err(error(format!(
                "game changed before install: {}; recover injection {}",
                change.path, operation.active.transaction_id
            )));
        }
        let destination = root.join(safe_game_rel(&change.path)?);
        if let Some(parent) = destination.parent() {
            fs::create_dir_all(parent)?;
        }
        let staged = operation.directory.join("results").join(index.to_string());
        if fingerprint(&staged)? != change.result {
            return Err(error(format!("prepared output changed: {}", change.path)));
        }
        if inspect_target(root, &change.path)? != change.original {
            return Err(error(format!(
                "game changed during install preparation: {}",
                change.path
            )));
        }
        rename_when_free_if(&staged, &destination, || {
            still(root, &change.path, &change.original)
        })?;
        hook(Step::Installed(index))?;
    }
    for change in &plan.files {
        if inspect_target(root, &change.path)?.as_ref() != Some(&change.result) {
            return Err(error(format!("committed output changed: {}", change.path)));
        }
    }
    publish(
        root,
        &operation.directory.join("applied-at.json"),
        &chrono::Utc::now(),
    )?;
    operation.set_phase(Phase::CommittedUnrecorded)?;
    hook(Step::FilesCommitted)?;
    let recorded = record(&report, &backup).map_err(|e| error(format!("injection {} committed files but recording failed: {e}; inspect injection status and recover before retry", operation.active.transaction_id)))?;
    hook(Step::Recorded)?;
    operation.set_phase(Phase::Completed)?;
    let work_cleaned = match cleanup_work(&operation) {
        Ok(()) => true,
        Err(e) => {
            report.warnings.push(format!(
                "private injection copy retained at {}: {e}",
                display_path(&operation.directory.join("work")).display()
            ));
            false
        }
    };
    if empty_plan && work_cleaned {
        // Recheck after recording and cleanup; neither a plugin nor an
        // external writer may turn an empty staged plan into data loss.
        if inventory(root, &selected, true)? != before {
            return Err(error(
                "game changed while completing an unchanged injection; backup retained",
            ));
        }
        unchanged(&mut backup, &mut report, &recorded)?;
    }
    report.warnings.push(format!(
        "injection {} completed; verified originals retained at {}",
        operation.active.transaction_id,
        display_path(&operation.directory.join("originals")).display()
    ));
    Ok((backup, report, recorded))
}

/// Validate every target and all original bytes before activating the plan.
fn check_before_install(operation: &Operation, plan: &Plan) -> Result<()> {
    let root = &operation.root;
    operation.plan()?;
    for change in &plan.files {
        let current = inspect_target(root, &change.path)?;
        if current != change.original || current.as_ref().is_some_and(|f| f.readonly) {
            return Err(error(format!(
                "game changed while staging injection: {}; no output installed",
                change.path
            )));
        }
    }
    for directory in &plan.created_dirs {
        if root.join(safe_game_rel(directory)?).try_exists()? {
            return Err(error(format!(
                "directory appeared while staging injection: {directory}"
            )));
        }
    }
    Ok(())
}

/// The store directory and the game folder its records must name.
fn initialize_store(
    root: &Path,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<(PathBuf, PathBuf)> {
    let store = root.join(STORE_DIR);
    let existing = store_root(root)?;
    if existing.is_none() {
        use std::io::Write;
        let mut initial = crate::patch::stream::StagingDir::create_prepared(root)?;
        let mut file = initial.create_file("store.json")?;
        let marker = StoreMarker {
            schema_version: SCHEMA,
            kind: "locust-injection-store".into(),
            game_root: root.to_owned(),
        };
        file.write_all(&serde_json::to_vec(&marker)?)?;
        file.sync_all()?;
        drop(file);
        hook(Step::StorePrepared)?;
        let temporary = initial.path().to_owned();
        initial.disarm();
        drop(initial); // release the directory's no-share-delete handle
        fs::rename(temporary, &store)?;
    }
    ensure_no_links(root, &Path::new(STORE_DIR).join("operations"))?;
    fs::create_dir_all(store.join("operations"))?;
    Ok((store, existing.unwrap_or_else(|| root.to_owned())))
}

/// Replace prepared contents of existing game files as one recoverable operation.
/// The caller must hold this lock across source reads, preparation, and this call.
/// Paths are relative to `lock.root()`; duplicates, links and reserved paths are
/// refused before publication. `installed` is a progress callback under the lock;
/// a returned error rolls back, while process termination leaves public recovery
/// responsible for restoring the entire plan. This never records Direct/Add outputs.
pub fn write_files_under_lock(
    lock: &GameLock,
    files: &[(PathBuf, Vec<u8>)],
    operation_label: &str,
    installed: impl FnMut(usize) -> Result<()>,
) -> Result<()> {
    write_files_and_record_under_lock(lock, files, operation_label, installed, || Ok(()))
}

/// Commit the recording after all writes verify, before closing the recovery
/// operation. Recording errors roll back files under the same game lock.
pub fn write_files_and_record_under_lock(
    lock: &GameLock,
    files: &[(PathBuf, Vec<u8>)],
    operation_label: &str,
    mut installed: impl FnMut(usize) -> Result<()>,
    record: impl FnOnce() -> Result<()>,
) -> Result<()> {
    ensure_no_pending_under_lock(lock)?;
    ensure_no_links(lock.root(), Path::new(".locust"))?;
    if matches!(
        PatchStore::new(lock.root()).status()?,
        crate::patch::PatchStatus::Interrupted(_)
    ) {
        return Err(error("an installed patch operation is unfinished; recover that patch before modifying this game"));
    }
    let mut record = Some(record);
    let result = write_files_with_hook(lock.root(), files, operation_label, &mut |step| {
        if let Step::Installed(index) = step {
            installed(index)?;
        }
        if matches!(step, Step::FilesCommitted) {
            record.take().expect("recording callback runs once")()?;
        }
        Ok(())
    });
    if let Err(cause) = result {
        if let Err(rollback) = recover_locked_root(
            lock.root(),
            InjectionRecoveryOptions::default(),
            &mut |_| Ok(()),
        ) {
            return Err(error(format!("{cause}; rollback failed: {rollback}; inspect injection status and recover before retry")));
        }
        return Err(cause);
    }
    Ok(())
}

fn write_files_with_hook(
    root: &Path,
    files: &[(PathBuf, Vec<u8>)],
    operation_label: &str,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<()> {
    use std::io::Write;

    if files.is_empty() {
        return Ok(());
    }
    if files.len() > MAX_FILES {
        return Err(error("too many prepared game files"));
    }
    let mut paths = BTreeSet::new();
    let mut changes = Vec::new();
    for (path, _) in files {
        let raw = path
            .to_str()
            .ok_or_else(|| error("non-UTF-8 game path"))?
            .replace('\\', "/");
        let relative = safe_game_rel(&raw)?;
        if !paths.insert(output_key(&relative)) {
            return Err(error("duplicate prepared game file"));
        }
        let original = inspect_target(root, &raw)?
            .ok_or_else(|| error(format!("missing prepared game file: {raw}")))?;
        if original.readonly {
            return Err(error(format!("read-only prepared game file: {raw}")));
        }
        // Check access without truncating. On Windows also check DELETE sharing,
        // so a reader denying replacement fails before journal/backup publication.
        let mut options = fs::OpenOptions::new();
        options.write(true);
        #[cfg(windows)]
        {
            use std::os::windows::fs::OpenOptionsExt;
            options.access_mode(0x4000_0000 | 0x0001_0000); // GENERIC_WRITE | DELETE
        }
        drop(options.open(root.join(relative))?);
        changes.push(Change {
            path: raw,
            original: Some(original.clone()),
            result: original,
        });
    }
    let (store, recorded_root) = initialize_store(root, hook)?;
    let active = Active {
        mode: None,
        schema_version: SCHEMA,
        transaction_id: uuid::Uuid::new_v4().to_string(),
        game_root: recorded_root,
        format: operation_label.into(),
        language: None,
    };
    let mut operation = initialize_operation(root, active, hook)?;
    publish(root, &store.join("active.json"), &operation.active)?;
    hook(Step::Preparing)?;
    fs::create_dir(operation.directory.join("originals"))?;
    fs::create_dir(operation.directory.join("results"))?;
    for (index, (change, (_, bytes))) in changes.iter_mut().zip(files).enumerate() {
        let source = root.join(safe_game_rel(&change.path)?);
        copy_verified(
            &source,
            &operation
                .directory
                .join("originals")
                .join(index.to_string()),
            change.original.as_ref().unwrap(),
        )?;
        let result = operation.directory.join("results").join(index.to_string());
        let mut output = File::create_new(&result)?;
        output.write_all(bytes)?;
        output.set_permissions(fs::metadata(&source)?.permissions())?;
        output.sync_all()?;
        drop(output);
        change.result = fingerprint(&result)?;
    }
    sync_directory_best_effort(&operation.directory.join("originals"));
    sync_directory_best_effort(&operation.directory.join("results"));
    let plan = Plan {
        schema_version: SCHEMA,
        transaction_id: operation.active.transaction_id.clone(),
        game_root: operation.active.game_root.clone(),
        prepared_at: Some(chrono::Utc::now()),
        files: changes,
        created_dirs: Vec::new(),
    };
    publish(root, &operation.directory.join("plan.json"), &plan)?;
    operation.plan()?;
    hook(Step::OutputsPrepared)?;
    for change in &plan.files {
        if inspect_target(root, &change.path)? != change.original {
            return Err(error(format!(
                "game changed while preparing {}",
                change.path
            )));
        }
    }
    operation.set_phase(Phase::Applying)?;
    hook(Step::PlanPublished)?;
    for (index, change) in plan.files.iter().enumerate() {
        let destination = root.join(safe_game_rel(&change.path)?);
        let parent = destination.parent().unwrap();
        // Reuse the owned staging guard used by durable JSON publication,
        // staging beside this destination to guarantee a same-volume rename.
        let stage = crate::patch::stream::StagingDir::create_prepared(parent)?;
        let temp = stage.child("prepared");
        let mut output = stage.create_file("prepared")?;
        let source = operation.directory.join("results").join(index.to_string());
        std::io::copy(&mut File::open(&source)?, &mut output)?;
        output.set_permissions(fs::metadata(&source)?.permissions())?;
        output.sync_all()?;
        drop(output);
        if fingerprint(&temp)? != change.result {
            return Err(error(format!("prepared output changed: {}", change.path)));
        }
        if inspect_target(root, &change.path)? != change.original {
            return Err(error(format!(
                "game changed before install: {}",
                change.path
            )));
        }
        rename_when_free_if(&temp, &destination, || {
            still(root, &change.path, &change.original)
        })?;
        sync_directory_best_effort(parent);
        hook(Step::Installed(index))?;
    }
    for change in &plan.files {
        if inspect_target(root, &change.path)?.as_ref() != Some(&change.result) {
            return Err(error(format!("committed output changed: {}", change.path)));
        }
    }
    hook(Step::FilesCommitted)?;
    operation.set_phase(Phase::FilesCompleted)?;
    Ok(())
}

fn initialize_operation(
    root: &Path,
    active: Active,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<Operation> {
    let parent = root.join(STORE_DIR).join("operations");
    let directory = parent.join(&active.transaction_id);
    let mut initial = crate::patch::stream::StagingDir::create_prepared(&parent)?;
    hook(Step::OperationCreated)?;
    for (name, bytes) in [
        ("phase.json", serde_json::to_vec(&Phase::Preparing)?),
        ("identity.json", serde_json::to_vec(&active)?),
    ] {
        use std::io::Write;
        let mut file = initial.create_file(name)?;
        file.write_all(&bytes)?;
        file.sync_all()?;
    }
    sync_directory_best_effort(initial.path());
    hook(Step::OperationPrepared)?;
    let temporary = initial.path().to_owned();
    initial.disarm();
    drop(initial); // release the directory's no-share-delete handle before rename
    fs::rename(temporary, &directory)?;
    sync_directory_best_effort(&parent);
    hook(Step::OperationPublished)?;
    Ok(Operation {
        root: root.to_owned(),
        directory,
        active,
        phase: Phase::Preparing,
    })
}

// Match durable JSON publication: files are synced strictly; directory syncing
// is best effort because not every supported filesystem permits it.
fn sync_directory_best_effort(path: &Path) {
    let mut options = fs::OpenOptions::new();
    options.read(true);
    #[cfg(windows)]
    {
        use std::os::windows::fs::OpenOptionsExt;
        options.custom_flags(0x0200_0000); // FILE_FLAG_BACKUP_SEMANTICS
    }
    let _ = options.open(path).and_then(|file| file.sync_all());
}

/// User-facing spelling of a path. `canonicalize` yields `\\?\` verbatim
/// prefixes on Windows; those stay on paths that are locked, opened, or
/// compared, and are removed only when a path is shown in a report.
pub fn display_path(path: &Path) -> PathBuf {
    use std::path::{Component, Prefix};

    let mut components = path.components().peekable();
    let Some(Component::Prefix(prefix)) = components.next() else {
        return path.to_path_buf();
    };
    let mut out = match prefix.kind() {
        Prefix::VerbatimDisk(disk) => {
            let letter = disk as char;
            let rooted = matches!(components.peek(), Some(Component::RootDir));
            PathBuf::from(if rooted {
                format!("{letter}:\\")
            } else {
                format!("{letter}:")
            })
        }
        Prefix::VerbatimUNC(server, share) => PathBuf::from(format!(
            r"\\{}\{}",
            server.to_string_lossy(),
            share.to_string_lossy()
        )),
        _ => return path.to_path_buf(),
    };
    for component in components {
        if matches!(component, Component::RootDir) {
            continue;
        }
        out.push(component.as_os_str());
    }
    out
}

fn new_scratch(path: &str, before: &Inventory) -> bool {
    let mut prefix = String::new();
    for component in path.split('/') {
        if !prefix.is_empty() {
            prefix.push('/');
        }
        prefix.push_str(component);
        if component
            .strip_prefix(".locust-stage-")
            .is_some_and(|id| uuid::Uuid::parse_str(id).is_ok())
            && !before.dirs.contains(&prefix)
        {
            return true;
        }
    }
    false
}

fn prepare(
    operation: &Operation,
    selected: &Path,
    before: &Inventory,
    untracked: &mut bool,
    inject: impl FnOnce(&Path, &Path) -> Result<InjectionReport>,
) -> Result<(InjectionReport, Plan)> {
    let work = operation.directory.join("work");
    fs::create_dir(&work)?;
    // The plugin can write its copy of a read-only file. The game's own is checked below.
    let copied = Inventory {
        files: before
            .files
            .iter()
            .map(|(path, value)| (path.clone(), value.writable()))
            .collect(),
        dirs: before.dirs.clone(),
    };
    // Publishing the expected copied inventory first permits conservative
    // cleanup even if copying or plugin execution is interrupted.
    publish(
        &operation.root,
        &operation.directory.join("work-inventory.json"),
        &copied,
    )?;
    for dir in &before.dirs {
        fs::create_dir_all(work.join(safe_game_rel(dir)?))?;
    }
    let mut copies = Vec::new();
    let mut bytes = 0u64;
    for (path, value) in &before.files {
        let rel = safe_game_rel(path)?;
        if let Some(parent) = work.join(&rel).parent() {
            fs::create_dir_all(parent)?;
        }
        bytes = bytes.saturating_add(value.size);
        copies.push((rel, value));
    }
    let workers = file_worker_count(copies.len(), bytes);
    bounded_file_work(&copies, workers, |(rel, value)| {
        ensure_no_links(&operation.root, rel)?;
        // Lost with the power, this copy is made again.
        copy_checked(&operation.root.join(rel), &work.join(rel), value, false)?;
        if value.readonly {
            make_writable(&work.join(rel))?;
        }
        Ok(())
    })?;
    let selected_copy = if selected.is_file() {
        work.join(selected.file_name().unwrap())
    } else {
        work.clone()
    };
    progress::step(progress::Step::Write, 0);
    let (injected, tracked) =
        crate::patch::stream::track_prepared_staging(|| inject(&work, &selected_copy));
    let mut report = injected?;
    // What a plugin keeps of the archives it replaced goes with the private copy.
    let private = [&work, &display_path(&work)].map(|path| path.display().to_string());
    report.warnings.retain(|warning| {
        let private = private.iter().any(|path| warning.contains(path));
        !(private && warning.starts_with("previous archive retained at "))
    });
    progress::step(progress::Step::Check, bytes);
    let after = inventory(&work, &work, false)?;
    for path in after.files.keys() {
        if new_scratch(path, before) && !tracked.owns_file(&work.join(path)) {
            *untracked = true;
            return Err(error(format!("untracked staging data left by plugin: {path}; private copy retained for diagnosis")));
        }
    }
    publish(
        &operation.root,
        &operation.directory.join("work-inventory.json"),
        &after,
    )?;
    for path in before.files.keys() {
        if !after.files.contains_key(path) {
            return Err(error(format!(
                "plugin removed an existing file; transactional deletion is unsupported: {path}"
            )));
        }
    }
    for path in &before.dirs {
        if !after.dirs.contains(path) {
            return Err(error(format!(
                "plugin removed an existing directory: {path}"
            )));
        }
    }
    for reported in &report.files_written {
        let absolute = if reported.is_absolute() {
            reported.clone()
        } else {
            work.join(reported)
        };
        // Archive virtual locators may use '/' even in a Windows verbatim
        // prefix. Compare resolved filesystem paths, as for the locked root.
        // The inventory above has already rejected links in the private copy.
        let absolute = absolute.canonicalize()?;
        let relative = absolute.strip_prefix(&work).map_err(|_| {
            error(format!(
                "plugin reported output outside its private copy: {}",
                reported.display()
            ))
        })?;
        let path = relative.to_string_lossy().replace('\\', "/");
        safe_game_rel(&path)?;
        if !after.files.contains_key(&path) || tracked.owns_file(&work.join(&path)) {
            return Err(error(format!(
                "plugin reported missing or private output: {path}"
            )));
        }
    }
    let read_only: Vec<_> = (before.files.iter())
        .filter(|(path, value)| value.readonly && copied.files.get(*path) != after.files.get(*path))
        .map(|(path, _)| path.as_str())
        .collect();
    if let Some(first) = read_only.first() {
        return Err(error(format!(
            "read-only game file: {first} ({} in total); clear its read-only attribute and inject again. The game was not changed",
            read_only.len()
        )));
    }
    fs::create_dir(operation.directory.join("originals"))?;
    fs::create_dir(operation.directory.join("results"))?;
    let mut changes = Vec::new();
    for (path, result) in &after.files {
        if copied.files.get(path) == Some(result) || tracked.owns_file(&work.join(path)) {
            continue;
        }
        let index = changes.len();
        let original = before.files.get(path).cloned();
        if let Some(value) = &original {
            copy_verified(
                &operation.root.join(safe_game_rel(path)?),
                &operation
                    .directory
                    .join("originals")
                    .join(index.to_string()),
                value,
            )?;
        }
        take_result(
            &work.join(safe_game_rel(path)?),
            &operation.directory.join("results").join(index.to_string()),
            result,
        )?;
        changes.push(Change {
            path: path.clone(),
            original,
            result: result.clone(),
        });
    }
    let created_dirs = after
        .dirs
        .difference(&before.dirs)
        .filter(|path| !tracked.owns_directory(&work.join(path)) && !new_scratch(path, before))
        .cloned()
        .collect();
    let plan = Plan {
        schema_version: SCHEMA,
        transaction_id: operation.active.transaction_id.clone(),
        game_root: operation.active.game_root.clone(),
        prepared_at: Some(chrono::Utc::now()),
        files: changes,
        created_dirs,
    };
    publish(
        &operation.root,
        &operation.directory.join("plan.json"),
        &plan,
    )?;
    report.files_modified = plan.files.len();
    report.files_written = plan
        .files
        .iter()
        .map(|f| display_path(&operation.root.join(&f.path)))
        .collect();
    report.classify_remaining_skips();
    Ok((report, plan))
}

pub fn recover(
    game_path: &Path,
    options: InjectionRecoveryOptions,
) -> Result<InjectionRecoveryReport> {
    recover_with_hook(game_path, options, &mut |_| Ok(()))
}

fn recover_with_hook(
    game_path: &Path,
    options: InjectionRecoveryOptions,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<InjectionRecoveryReport> {
    let lock = GameLock::acquire(&root_for(game_path)?)?;
    recover_locked_root(lock.root(), options, hook)
}

fn recover_locked_root(
    root: &Path,
    options: InjectionRecoveryOptions,
    hook: &mut impl FnMut(Step) -> Result<()>,
) -> Result<InjectionRecoveryReport> {
    let mut report = InjectionRecoveryReport {
        transaction_id: None,
        restored: 0,
        removed: 0,
        preserved_conflicts: Vec::new(),
        messages: Vec::new(),
    };
    let loaded = load(root)?;
    if let Some(expected) = &options.expected_transaction_id {
        let actual = loaded.as_ref().and_then(|operation| {
            operation
                .phase
                .pending()
                .map(|_| operation.active.transaction_id.as_str())
        });
        if actual != Some(expected.as_str()) {
            return Err(error(
                "injection recovery operation changed; inspect its status again before recovering",
            ));
        }
    }
    cleanup_initialization_remnants(root, &mut report.messages)?;
    let Some(mut operation) = loaded else {
        report.messages.push("no unfinished injection".into());
        return Ok(report);
    };
    if operation.phase.pending().is_none() {
        report.messages.push("no unfinished injection".into());
        return Ok(report);
    }
    report.transaction_id = Some(operation.active.transaction_id.clone());
    if operation.phase == Phase::Preparing {
        if let Err(e) = abort(&mut operation, false, hook)? {
            report
                .messages
                .push(format!("private preparation retained for diagnosis: {e}"));
        }
        report
            .messages
            .push("interrupted preparation canceled; no game files were installed".into());
        return Ok(report);
    }
    let plan = operation.plan()?;
    let current: Vec<_> = plan
        .files
        .iter()
        .map(|c| inspect_target(root, &c.path))
        .collect::<Result<_>>()?;
    hook(Step::RecoverySnapshot)?;
    for (change, value) in plan.files.iter().zip(&current) {
        if value != &change.original && value.as_ref().is_some_and(|f| f.readonly) {
            return Err(error(format!(
                "read-only recovery destination: {}; clear its read-only flag before retrying",
                change.path
            )));
        }
    }
    // Classification and force preservation share one immutable byte snapshot.
    // Never adopt a later read of unknown bytes as an authorized baseline.
    let conflicts = conflicts_from_snapshot(&plan, &current);
    if !conflicts.is_empty() && !options.force {
        return Err(error(format!("injection recovery refused before any mutation: {}. Preserve or explicitly force recovery of these edited files", conflicts.iter().map(|c| c.path.as_str()).collect::<Vec<_>>().join(", "))));
    }
    // Preserve every conflicting regular file before the first restore/delete.
    // Force never bypasses path/type/backup validation above.
    if !conflicts.is_empty() {
        ensure_no_links(&operation.directory, Path::new("conflicts"))?;
        fs::create_dir_all(operation.directory.join("conflicts"))?;
        let preserved = operation
            .directory
            .join("conflicts")
            .join(uuid::Uuid::new_v4().to_string());
        fs::create_dir(&preserved)?;
        let mut preserved_manifest = BTreeMap::new();
        for (index, change) in plan.files.iter().enumerate() {
            if conflicts.iter().any(|c| c.path == change.path) {
                let destination = preserved.join(index.to_string());
                copy_verified(
                    &root.join(safe_game_rel(&change.path)?),
                    &destination,
                    current[index].as_ref().unwrap(),
                )?;
                preserved_manifest.insert(
                    index.to_string(),
                    (change.path.clone(), current[index].clone()),
                );
                report.preserved_conflicts.push(destination);
            }
        }
        publish(root, &preserved.join("manifest.json"), &preserved_manifest)?;
    }
    for (change, expected) in plan.files.iter().zip(&current) {
        if inspect_target(root, &change.path)? != *expected {
            return Err(error(format!(
                "file changed during recovery preflight: {}; no game files restored",
                change.path
            )));
        }
    }
    operation.set_phase(Phase::RollingBack)?;
    for (index, change) in plan.files.iter().enumerate() {
        let now = inspect_target(root, &change.path)?;
        if now != current[index] {
            return Err(error(format!(
                "file changed during recovery: {}; retry after inspection",
                change.path
            )));
        }
        if now == change.original {
            continue;
        }
        let destination = root.join(safe_game_rel(&change.path)?);
        if let Some(original) = &change.original {
            let stage = crate::patch::stream::StagingDir::create_prepared(&operation.directory)?;
            let temp = stage.child("restore");
            let mut output = stage.create_file("restore")?;
            std::io::copy(
                &mut File::open(
                    operation
                        .directory
                        .join("originals")
                        .join(index.to_string()),
                )?,
                &mut output,
            )?;
            output.sync_all()?;
            drop(output);
            fs::set_permissions(
                &temp,
                fs::metadata(
                    operation
                        .directory
                        .join("originals")
                        .join(index.to_string()),
                )?
                .permissions(),
            )?;
            if fingerprint(&temp)? != *original {
                return Err(error(format!(
                    "backup changed during recovery: {}",
                    change.path
                )));
            }
            ensure_no_links(root, &safe_game_rel(&change.path)?)?;
            if let Some(parent) = destination.parent() {
                fs::create_dir_all(parent)?;
            }
            if inspect_target(root, &change.path)? != now {
                return Err(error(format!(
                    "file changed while preparing recovery: {}",
                    change.path
                )));
            }
            rename_when_free_if(&temp, &destination, || still(root, &change.path, &now))?;
            report.restored += 1;
        } else if now.is_some() {
            fs::remove_file(destination)?;
            report.removed += 1;
        }
        hook(Step::Restored(index))?;
    }
    let mut dirs: Vec<_> = plan.created_dirs.iter().collect();
    dirs.sort_by_key(|s| std::cmp::Reverse(s.matches('/').count()));
    for raw in dirs {
        ensure_no_links(root, &safe_game_rel(raw)?)?;
        let _ = fs::remove_dir(root.join(raw));
    }
    for change in &plan.files {
        if inspect_target(root, &change.path)? != change.original {
            return Err(error(format!(
                "file changed before recovery completion: {}",
                change.path
            )));
        }
    }
    operation.set_phase(Phase::RolledBack)?;
    if let Err(e) = cleanup_work(&operation) {
        report
            .messages
            .push(format!("private copy retained for diagnosis: {e}"));
    }
    report.messages.push("injection restored to its verified pre-injection files; project recordings were not changed".into());
    Ok(report)
}

#[cfg(test)]
#[path = "injection_transaction_tests.rs"]
mod tests;

#[cfg(test)]
mod prepared_file_tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn a_large_inventory_names_every_file_with_its_own_hash() {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir(root.join("data")).unwrap();
        for index in 0..10_u8 {
            let bytes = vec![index; 1024 * 1024 + usize::from(index)];
            fs::write(root.join(format!("data/{index}.bin")), bytes).unwrap();
        }
        let found = inventory(&root, &root, true).unwrap();
        assert_eq!(found.dirs.len(), 1);
        assert_eq!(found.files.len(), 10);
        for (name, print) in &found.files {
            assert_eq!(*print, fingerprint(&root.join(name)).unwrap(), "{name}");
        }
    }

    #[test]
    fn registration_recording_failure_restores_files_and_preserves_database() {
        let (_temp, root, files) = fixture();
        let db = crate::database::Database::open_in_memory().unwrap();
        let pack = root.join("data/lang_g_es.json");
        fs::write(&pack, b"Spanish pack").unwrap();
        db.record_injection(Some("es"), &root, &[pack]).unwrap();
        let before = db.get_injection(Some("es")).unwrap().unwrap();
        db.fail_registration_recording();
        let backup = crate::database::RecordedBackup {
            id: "registration-backup".into(),
            source_path: root.clone(),
            storage_root: None,
        };
        let written: Vec<_> = files.iter().map(|(rel, _)| root.join(rel)).collect();
        let result = write_files_with_hook(&root, &files, "register-language", &mut |step| {
            if step == Step::FilesCommitted {
                db.extend_injection_with_registration_backup(&before, &written, &backup)?;
            }
            Ok(())
        });
        assert!(result
            .unwrap_err()
            .to_string()
            .contains("recording failure"));
        recover_locked_root(&root, Default::default(), &mut |_| Ok(())).unwrap();
        for (rel, _) in files {
            assert_eq!(fs::read(root.join(rel)).unwrap(), b"original bytes");
        }
        assert_eq!(db.get_injection(Some("es")).unwrap().unwrap(), before);
        assert!(db.registration_backups(Some("es")).unwrap().is_empty());
    }

    // Private, exclusively owned fixtures exercise the transaction engine without
    // the per-user lock directory, which some CI sandboxes cannot write. Public
    // locking and process-death recovery are also tested by locust-formats.
    fn fixture() -> (tempfile::TempDir, PathBuf, Vec<(PathBuf, Vec<u8>)>) {
        let temp = tempfile::tempdir().unwrap();
        let root = temp.path().canonicalize().unwrap();
        fs::create_dir(root.join("js")).unwrap();
        fs::create_dir(root.join("data")).unwrap();
        let files = vec![
            (
                PathBuf::from("js/plugins.js"),
                b"var languages = ['en', 'es'];".to_vec(),
            ),
            (
                PathBuf::from("data/Map001.json"),
                br#"{"languages":["en","es"]}"#.to_vec(),
            ),
        ];
        for (path, _) in &files {
            fs::write(root.join(path), b"original bytes").unwrap();
        }
        (temp, root, files)
    }

    #[cfg(windows)]
    #[test]
    fn a_prepared_file_replaces_one_that_is_held_for_a_moment() {
        let (_temp, root, files) = fixture();
        write_files_with_hook(&root, &files, "register-language", &mut |step| {
            if step == Step::PlanPublished {
                super::tests::hold_for_a_moment(&root.join(&files[0].0));
            }
            Ok(())
        })
        .unwrap();
        for (path, bytes) in &files {
            assert_eq!(&fs::read(root.join(path)).unwrap(), bytes);
        }
    }

    #[test]
    fn recovery_restores_the_whole_prepared_plan_after_each_interruption() {
        for stop in [
            Step::Preparing,
            Step::OutputsPrepared,
            Step::PlanPublished,
            Step::Installed(0),
            Step::Installed(1),
            Step::FilesCommitted,
        ] {
            let (_temp, root, files) = fixture();
            let result = write_files_with_hook(&root, &files, "register-language", &mut |step| {
                if step == stop {
                    Err(error("interrupted"))
                } else {
                    Ok(())
                }
            });
            assert!(result.is_err(), "{stop:?}");
            let operation = load(&root).unwrap().unwrap();
            assert!(operation.phase.pending().is_some());
            if operation.phase != Phase::Preparing {
                let plan = operation.plan().unwrap();
                assert_eq!(plan.files.len(), files.len());
                assert!(conflicts(&root, &plan).unwrap().is_empty());
            }
            recover_locked_root(&root, Default::default(), &mut |_| Ok(())).unwrap();
            for (path, _) in &files {
                assert_eq!(fs::read(root.join(path)).unwrap(), b"original bytes");
            }
            assert!(load(&root).unwrap().unwrap().phase.pending().is_none());
            assert!(game_status(&root).unwrap().injections.is_empty());
            assert_eq!(
                recover_locked_root(&root, Default::default(), &mut |_| Ok(()))
                    .unwrap()
                    .restored,
                0
            );
        }
    }

    #[test]
    fn prepared_crash_child() {
        let Some(root) = std::env::var_os("LOCUST_PREPARED_CRASH_GAME") else {
            return;
        };
        let files = vec![
            (
                PathBuf::from("js/plugins.js"),
                b"complete new plugins".to_vec(),
            ),
            (
                PathBuf::from("data/Map001.json"),
                b"complete new map".to_vec(),
            ),
        ];
        write_files_with_hook(Path::new(&root), &files, "register-language", &mut |step| {
            if step == Step::Installed(0) {
                std::process::exit(86);
            }
            Ok(())
        })
        .unwrap();
        panic!("crash hook was not reached");
    }

    #[test]
    fn prepared_process_death_leaves_a_recoverable_unit() {
        let (_temp, root, files) = fixture();
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "injection_transaction::prepared_file_tests::prepared_crash_child",
                "--nocapture",
            ])
            .env("LOCUST_PREPARED_CRASH_GAME", &root)
            .output()
            .unwrap();
        assert_eq!(
            child.status.code(),
            Some(86),
            "{}",
            String::from_utf8_lossy(&child.stderr)
        );
        assert_eq!(
            fs::read(root.join(&files[0].0)).unwrap(),
            b"complete new plugins"
        );
        assert_eq!(fs::read(root.join(&files[1].0)).unwrap(), b"original bytes");
        let operation = load(&root).unwrap().unwrap();
        assert_eq!(operation.phase, Phase::Applying);
        assert_eq!(operation.plan().unwrap().files.len(), 2);
        let recovered = recover_locked_root(&root, Default::default(), &mut |_| Ok(())).unwrap();
        assert_eq!(recovered.restored, 1);
        for (path, _) in files {
            assert_eq!(fs::read(root.join(path)).unwrap(), b"original bytes");
        }
    }

    #[test]
    fn prepared_files_replace_open_readers_and_preserve_injection_recordings() {
        let (_temp, root, files) = fixture();
        let mut readers: Vec<_> = files
            .iter()
            .map(|(path, _)| File::open(root.join(path)).unwrap())
            .collect();
        // Seed real Direct transaction evidence without touching a project DB.
        write_files_with_hook(&root, &files[..1], "rpgmaker_mv", &mut |_| Ok(())).unwrap();
        let mut prior = load(&root).unwrap().unwrap();
        prior.active.mode = Some(InjectionMode::Direct);
        publish(&root, &prior.directory.join("identity.json"), &prior.active).unwrap();
        publish(
            &root,
            &root.join(STORE_DIR).join("active.json"),
            &prior.active,
        )
        .unwrap();
        prior.set_phase(Phase::Completed).unwrap();
        let before = serde_json::to_value(game_status(&root).unwrap()).unwrap();
        let recorded_plan = fs::read(prior.directory.join("plan.json")).unwrap();
        write_files_with_hook(&root, &files, "register-language", &mut |_| Ok(())).unwrap();
        for ((path, expected), reader) in files.iter().zip(&mut readers) {
            let mut observed = Vec::new();
            reader.read_to_end(&mut observed).unwrap();
            assert_eq!(observed, b"original bytes");
            assert_eq!(&fs::read(root.join(path)).unwrap(), expected);
        }
        assert_eq!(
            serde_json::to_value(game_status(&root).unwrap()).unwrap(),
            before
        );
        assert_eq!(
            fs::read(prior.directory.join("plan.json")).unwrap(),
            recorded_plan
        );
        assert_eq!(load(&root).unwrap().unwrap().phase, Phase::FilesCompleted);
    }

    #[test]
    fn prepared_plan_refuses_unsafe_or_duplicate_paths_before_publication() {
        for invalid in [
            "../escape",
            ".locust/state",
            ".locust-injections/active.json",
            "js/plugins.js",
        ] {
            let (_temp, root, mut files) = fixture();
            files.push((invalid.into(), b"bad".to_vec()));
            assert!(
                write_files_with_hook(&root, &files, "register-language", &mut |_| Ok(())).is_err()
            );
            assert!(!root.join(STORE_DIR).exists());
            assert_eq!(
                fs::read(root.join("js/plugins.js")).unwrap(),
                b"original bytes"
            );
        }
    }

    #[test]
    fn recovery_preserves_external_edits_until_explicit_force() {
        let (_temp, root, files) = fixture();
        assert!(
            write_files_with_hook(&root, &files, "register-language", &mut |step| {
                if step == Step::Installed(0) {
                    Err(error("interrupted"))
                } else {
                    Ok(())
                }
            })
            .is_err()
        );
        fs::write(root.join(&files[0].0), b"external edit").unwrap();
        assert!(recover_locked_root(&root, Default::default(), &mut |_| Ok(())).is_err());
        assert_eq!(fs::read(root.join(&files[0].0)).unwrap(), b"external edit");
        let recovered = recover_locked_root(
            &root,
            InjectionRecoveryOptions {
                force: true,
                ..Default::default()
            },
            &mut |_| Ok(()),
        )
        .unwrap();
        assert_eq!(recovered.preserved_conflicts.len(), 1);
        assert_eq!(
            fs::read(&recovered.preserved_conflicts[0]).unwrap(),
            b"external edit"
        );
        for (path, _) in files {
            assert_eq!(fs::read(root.join(path)).unwrap(), b"original bytes");
        }
    }
}
