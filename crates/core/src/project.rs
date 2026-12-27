use std::path::{Path, PathBuf};

use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::config::AppConfig;
use crate::database::{
    fold_path_case, path_identity_key, paths_identical, sha256_hex, Database, EntryFilter,
    GuardedMerge,
};
use crate::error::{LocustError, Result};
use crate::extraction::{resolve_game_root, FormatRegistry};
use crate::file_identity::same_file;
use crate::injection_transaction::{injected_file_in_place, output_key};
use crate::models::{OutputMode, StringEntry, INJECTION_SOURCE_METADATA_KEY};

/// Hold the shared game lock throughout extraction and database merge, so an
/// injector in another process cannot turn a mixed generation into new source.
/// A directly selected file uses the same parent lock as single-file injection.
pub fn lock_game_source(path: &Path) -> Result<crate::patch::GameLock> {
    let lock = lock_saved_game(path)?;
    crate::extraction::refuse_unfinished_copy(lock.root())?;
    crate::backup::refuse_unfinished_restore(lock.root(), None)?;
    Ok(lock)
}

/// For a project that is only opened: its translations stay within reach.
fn lock_saved_game(path: &Path) -> Result<crate::patch::GameLock> {
    let selected = path.canonicalize()?;
    let root = if selected.is_file() {
        selected
            .parent()
            .ok_or_else(|| LocustError::ProjectNotFound("selected file has no parent".into()))?
    } else {
        selected.as_path()
    };
    let lock = crate::patch::GameLock::acquire(root)?;
    crate::injection_transaction::ensure_no_injection_pending(&lock)?;
    Ok(lock)
}

fn source_plugin<'a>(
    registry: &'a FormatRegistry,
    raw: &Path,
    resolved: &Path,
    format_id: Option<&str>,
) -> Result<&'a dyn crate::extraction::FormatPlugin> {
    let plugin = if let Some(id) = format_id {
        registry
            .get(id)
            .ok_or_else(|| LocustError::UnsupportedFormat(format!("Unknown format: {id}")))?
    } else {
        registry
            .detect(resolved)
            .ok_or_else(|| LocustError::UnsupportedFormat("format not detected".into()))?
    };
    plugin.validate_source(raw)?;
    if raw != resolved {
        plugin.validate_source(resolved)?;
    }
    Ok(plugin)
}

/// Outcome of opening a game into the live [`Database`] (merge, never wipe).
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ProjectOpenOutcome {
    pub format_id: String,
    pub format_name: String,
    pub total_strings: usize,
    pub project_path: PathBuf,
    pub project_name: String,
    pub supported_modes: Vec<OutputMode>,
    pub database_path: PathBuf,
    pub added: usize,
    pub updated: usize,
    pub stale_source_reset: usize,
    pub removed: usize,
    pub preserved_translations: usize,
    #[serde(default)]
    pub extraction_warnings: Vec<String>,
    /// The project as it was before the game lost some translated rows.
    #[serde(default)]
    pub project_copy: Option<PathBuf>,
}

/// Advisory choice for folder opening; confirmation must revalidate the proof.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ProjectOpenPreflight {
    Extract,
    ResumeAvailable {
        database_path: PathBuf,
        project_path: PathBuf,
        format_id: String,
    },
    NeedsAttention {
        reason: String,
    },
}

/// Advisory, read-only verification: no merge, writability probe or game lock, and
/// an extraction only for a game with a patch installed. SQLite reads include WAL and may create WAL/SHM sidecars.
pub fn preflight_project_open(
    registry: &FormatRegistry,
    raw_path: &Path,
    format_id: Option<&str>,
) -> Result<ProjectOpenPreflight> {
    preflight_project_open_with(registry, raw_path, format_id, &AppConfig::config_dir())
}

fn preflight_project_open_with(
    registry: &FormatRegistry,
    raw_path: &Path,
    format_id: Option<&str>,
    config_dir: &Path,
) -> Result<ProjectOpenPreflight> {
    let verify = || -> Result<ProjectOpenPreflight> {
        let path = resolve_game_root(raw_path, registry);
        if format_id.is_some() || registry.detect(&path).is_some() {
            source_plugin(registry, raw_path, &path, format_id)?;
        }
        crate::backup::refuse_unfinished_restore(game_folder(&path), None)?;
        let existing =
            owned_saved_dbs_with(&path, config_dir, |candidate| std::fs::metadata(candidate))?;
        if existing.len() > 1 {
            return Err(ambiguous_saved_dbs_error(&existing));
        }
        let mut recordings = Vec::new();
        let mut translated_files = Vec::new();
        let mut translated = false;
        if let Some(database_path) = existing.first() {
            probe_locust_project_db(database_path)?;
            let saved = Database::read_project_snapshot(database_path)?;
            for lang in saved.list_recorded_langs()? {
                if let Some(recording) = saved.get_injection(lang.as_deref())? {
                    recordings.push(recording);
                }
            }
            if let Some(from) = moved_from(&recordings, &path) {
                for recording in &mut recordings {
                    if paths_identical(&recording.root, &from) {
                        recording.root = game_folder(&path).to_path_buf();
                    }
                }
            }
            saved_extraction_warnings(&saved)?;
            translated_files = saved.translated_files()?;
            let stats = saved.get_stats()?;
            translated = stats.translated + stats.reviewed + stats.approved > 0;
        }
        let injected = crate::injection_transaction::verify_saved_direct_recordings(
            &path,
            &recordings,
            &translated_files,
        );
        let store = crate::patch::PatchStore::new(game_folder(&path));
        if translated && !matches!(injected, Ok(Some(_))) && store.patched_file(|_| true)?.is_some()
        {
            // The patch can have files that the game reads before those of the rows.
            let entries = source_plugin(registry, raw_path, &path, format_id)?.extract(&path)?;
            refuse_patched_game(&path, entries.iter().map(|entry| entry.file_path.as_path()))?;
        }
        let Some(committed_format) = injected? else {
            return Ok(ProjectOpenPreflight::Extract);
        };
        let plugin = registry.get(&committed_format).ok_or_else(|| {
            LocustError::UnsupportedFormat(format!("Unknown format: {committed_format}"))
        })?;
        plugin.validate_source(raw_path)?;
        plugin.validate_source(&path)?;
        if format_id.is_some_and(|fid| fid != committed_format)
            || !plugin.supported_modes().contains(&OutputMode::Replace)
            || plugin.stability() == crate::extraction::FormatStability::ComingSoon
        {
            return Err(LocustError::InjectionError(
                "saved Direct project format is incompatible".into(),
            ));
        }
        Ok(ProjectOpenPreflight::ResumeAvailable {
            database_path: existing[0].clone(),
            project_path: path,
            format_id: committed_format,
        })
    };
    Ok(match verify() {
        Ok(outcome) => outcome,
        Err(error) => ProjectOpenPreflight::NeedsAttention {
            reason: error.to_string(),
        },
    })
}

/// The folder that injections into this game record: a directly selected file
/// belongs to the folder that holds it.
fn game_folder(path: &Path) -> &Path {
    match path.parent() {
        Some(parent) if path.is_file() => parent,
        _ => path,
    }
}

/// Where this project's injected game used to be, when its files and their
/// injection history are now in `path`. A folder that is still there did not
/// move: the recording is of that copy.
fn moved_from(recordings: &[crate::database::InjectionRecording], path: &Path) -> Option<PathBuf> {
    recordings
        .iter()
        .find(|recording| {
            crate::database::is_absolute_anywhere(&recording.root)
                && !recording.root.try_exists().unwrap_or(true)
                && crate::injection_transaction::holds_recorded_injection(path, recording)
                    .unwrap_or(false)
        })
        .map(|recording| recording.root.clone())
}

/// Recordings and rows name absolute paths: after a move, point them at the
/// folder the game is in now, so it can be injected and packed again.
pub fn follow_moved_game(db: &Database, path: &Path) -> Result<()> {
    let recordings = saved_recordings(db)?;
    if let Some(from) = moved_from(&recordings, path) {
        db.relocate_game(&from, &std::path::absolute(game_folder(path))?)?;
    }
    Ok(())
}

/// Confirm a saved Direct project under the same source lock as extraction.
/// Revalidate candidate selection and every physical member before switching
/// the live database. Never recursively acquire the non-reentrant game lock.
pub fn open_verified_saved_project(
    db: &Database,
    registry: &FormatRegistry,
    database_path: &Path,
    game_path: &Path,
    format_id: &str,
) -> Result<ProjectOpenOutcome> {
    let path = resolve_game_root(game_path, registry);
    source_plugin(registry, game_path, &path, Some(format_id))?;
    let _source_lock = lock_game_source(&path)?;
    match preflight_project_open(registry, &path, Some(format_id))? {
        ProjectOpenPreflight::ResumeAvailable {
            database_path: candidate,
            ..
        } if same_saved_db(&candidate, database_path) => {
            let saved = Database::read_project_snapshot(&candidate)?;
            let total = saved.get_stats()?.total;
            let warnings = saved_extraction_warnings(&saved)?;
            open_project_db_under_lock(
                db,
                registry,
                &candidate,
                &path,
                format_id,
                total,
                SavedProjectOpen::Verified(warnings),
            )
        }
        ProjectOpenPreflight::NeedsAttention { reason } => Err(LocustError::InjectionError(reason)),
        _ => Err(LocustError::InjectionError(
            "saved Direct project selection is no longer verified".into(),
        )),
    }
}

/// Project-level diagnostics carried by Unreal extraction. Bound the persisted
/// presentation separately from the archive parser's detailed diagnostics.
pub fn extraction_warnings(entries: &[StringEntry]) -> Vec<String> {
    let mut warnings = std::collections::BTreeSet::new();
    for entry in entries {
        if let Some(values) = entry
            .metadata
            .get("iostore_unread_containers")
            .and_then(|v| v.as_array())
        {
            for value in values.iter().take(128) {
                if let Some(message) = value.as_str().filter(|s| !s.is_empty()) {
                    warnings.insert(message.chars().take(2048).collect::<String>());
                    if warnings.len() >= 128 {
                        return warnings.into_iter().collect();
                    }
                }
            }
        }
    }
    warnings.into_iter().collect()
}

pub fn saved_extraction_warnings(db: &Database) -> Result<Vec<String>> {
    match db.get_project_metadata("extraction_warnings")? {
        Some(value) => Ok(serde_json::from_value(value)?),
        None => Ok(Vec::new()),
    }
}

const WINDOWS_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM0", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7",
    "COM8", "COM9", "LPT0", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
    "CLOCK$",
];

/// Sanitize a game folder name for use as a file stem (no separators, no
/// reserved Windows device names).
pub fn sanitize_project_stem(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    for c in name.chars() {
        if c.is_control() || matches!(c, '/' | '\\' | ':' | '*' | '?' | '"' | '<' | '>' | '|') {
            out.push('_');
        } else {
            out.push(c);
        }
    }
    let trimmed = out
        .trim_matches(|c: char| c == ' ' || c == '.' || c == '_')
        .to_string();
    let mut stem = if trimmed.is_empty() {
        "project".to_string()
    } else {
        trimmed
    };
    let upper = stem.to_ascii_uppercase();
    if WINDOWS_RESERVED.iter().any(|r| *r == upper) {
        stem = format!("_{stem}");
    }
    stem
}

fn dir_is_writable(dir: &Path) -> bool {
    if !dir.exists() {
        return false;
    }
    let probe = dir.join(format!(".locust-write-{}", uuid::Uuid::new_v4()));
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&probe)
    {
        Ok(_) => {
            let _ = std::fs::remove_file(&probe);
            true
        }
        Err(_) => false,
    }
}

fn short_path_hash(game_root: &Path) -> String {
    let key = if game_root.is_absolute() {
        game_root.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(game_root))
            .unwrap_or_else(|_| game_root.to_path_buf())
    };
    let hex = sha256_hex(key.to_string_lossy().as_bytes());
    hex.chars().take(8).collect()
}

// Reserve SQLite's longest sidecar suffix (-journal), including initial open.
const MAX_DB_COMPONENT_BYTES: usize = 255 - 8;
const DB_SUFFIX: &str = ".locust.db";
const GAME_ROOT_IDENTITY: &str = "game_root_identity";

fn raw_project_name(game_root: &Path) -> String {
    game_root
        .file_name()
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_else(|| "project".to_string())
}

fn project_db_filename(game_root: &Path, directory: &Path, with_hash: bool) -> String {
    #[cfg(windows)]
    let max_bytes = {
        // SQLite's default Windows VFS also limits the full path to MAX_PATH.
        // UTF-8 bounds are conservative for UTF-16, including non-BMP names.
        let directory = std::path::absolute(directory).unwrap_or_else(|_| directory.to_path_buf());
        let parent_units = directory.to_string_lossy().encode_utf16().count();
        MAX_DB_COMPONENT_BYTES.min(259_usize.saturating_sub(parent_units + 1 + 8))
    };
    #[cfg(not(windows))]
    let max_bytes = {
        let _ = directory;
        MAX_DB_COMPONENT_BYTES
    };
    let raw = raw_project_name(game_root);
    let stem = sanitize_project_stem(&raw);
    if !with_hash
        && stem.len() + DB_SUFFIX.len() <= max_bytes
        && project_stem_unambiguous(game_root).unwrap_or(false)
    {
        return format!("{stem}{DB_SUFFIX}");
    }
    let hash = short_path_hash(game_root);
    let limit = max_bytes.saturating_sub(DB_SUFFIX.len() + 1 + hash.len());
    let mut end = stem.len().min(limit);
    while !stem.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}-{hash}{DB_SUFFIX}", &stem[..end])
}

/// Preferred: `<parent>/<game_name>.locust.db` for unambiguous names.
/// Sanitized, colliding and overlong names use a bounded stem plus a path hash. An unwritable
/// parent falls back to `config_dir/projects/<stem>-<hash>.locust.db`.
pub fn resolve_project_db_path(game_root: &Path) -> PathBuf {
    resolve_project_db_path_with(game_root, &AppConfig::config_dir(), dir_is_writable)
}

fn resolve_project_db_path_with(
    game_root: &Path,
    config_dir: &Path,
    writable: impl Fn(&Path) -> bool,
) -> PathBuf {
    if let Some(parent) = game_root.parent() {
        if !parent.as_os_str().is_empty() && writable(parent) {
            return parent.join(project_db_filename(game_root, parent, false));
        }
    }
    let directory = config_dir.join("projects");
    directory.join(project_db_filename(game_root, &directory, true))
}

/// Generated and valid legacy paths, without probing parent writability.
/// Ownership is checked separately before any automatic reuse.
pub(crate) fn saved_project_db_candidates(game_root: &Path, config_dir: &Path) -> Vec<PathBuf> {
    let parent = game_root.parent().filter(|p| !p.as_os_str().is_empty());
    let mut out = Vec::with_capacity(4);
    if let Some(parent) = parent {
        out.push(parent.join(project_db_filename(game_root, parent, false)));
    }
    let fallback_dir = config_dir.join("projects");
    out.push(fallback_dir.join(project_db_filename(game_root, &fallback_dir, true)));

    let stem = sanitize_project_stem(&raw_project_name(game_root));
    let hash = short_path_hash(game_root);
    let mut legacy = Vec::new();
    // Still validate legacy files so corruption is reported. The ownership
    // check below excludes ambiguous plain names even with a matching stamp.
    if let Some(parent) = parent {
        legacy.push(parent.join(format!("{stem}{DB_SUFFIX}")));
    }
    legacy.push(fallback_dir.join(format!("{stem}-{hash}{DB_SUFFIX}")));
    for path in legacy {
        let name = path.file_name().unwrap().to_string_lossy();
        // Do not stat an impossible legacy component: ENAMETOOLONG must not
        // hide the valid bounded candidate. Windows measures UTF-16 units.
        #[cfg(windows)]
        let fits = name.encode_utf16().count() <= 255;
        #[cfg(not(windows))]
        let fits = name.len() <= 255;
        if fits && !out.contains(&path) {
            out.push(path);
        }
    }
    out
}

/// Plain adjacent names are safe only when sanitization changes nothing and
/// no sibling folder collapses to that stem. Path stamps are informational for
/// these names, so a game and its adjacent database can move together.
fn project_stem_unambiguous(game_root: &Path) -> Result<bool> {
    let raw = raw_project_name(game_root);
    let stem = sanitize_project_stem(&raw);
    if stem != raw {
        return Ok(false);
    }
    let parent = game_root
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or(Path::new("."));
    for sibling in std::fs::read_dir(parent)? {
        let sibling = sibling?;
        let sibling_path = sibling.path();
        if path_identity_key(&sibling_path) == path_identity_key(game_root) {
            continue;
        }
        if sibling_path.is_dir()
            && fold_path_case(&sanitize_project_stem(
                &sibling.file_name().to_string_lossy(),
            )) == fold_path_case(&stem)
        {
            return Ok(false);
        }
    }
    Ok(true)
}

fn identity_matches_game(
    database_path: &Path,
    identity: Option<serde_json::Value>,
    game_root: &Path,
) -> Result<bool> {
    let unambiguous = project_stem_unambiguous(game_root)?;
    if let Some(parent) = game_root.parent() {
        let plain = parent.join(format!(
            "{}{DB_SUFFIX}",
            sanitize_project_stem(&raw_project_name(game_root))
        ));
        if same_saved_db(database_path, &plain) {
            return Ok(unambiguous);
        }
    }
    match identity {
        Some(identity) => Ok(identity == serde_json::json!(path_identity_key(game_root))),
        None => Ok(unambiguous),
    }
}

/// The game that the desktop recorded in this project, when it is not the one in
/// `game_root`. `None` also when nothing was recorded.
pub fn other_game_of_project(
    db: &Database,
    database_path: &Path,
    game_root: &Path,
) -> Result<Option<String>> {
    let identity = db.get_project_metadata(GAME_ROOT_IDENTITY)?;
    let Some(serde_json::Value::String(owner)) = identity else {
        return Ok(None);
    };
    let same = owner == path_identity_key(game_root)
        || identity_matches_game(database_path, Some(owner.clone().into()), game_root)?;
    Ok((!same).then_some(owner))
}

/// Read-only ownership probe, including DBs predating project_metadata.
fn saved_db_belongs_to_game(database_path: &Path, game_root: &Path) -> Result<bool> {
    let mut missing_sidecar = false;
    for suffix in ["-wal", "-shm"] {
        let mut name = database_path.as_os_str().to_os_string();
        name.push(suffix);
        missing_sidecar |= !PathBuf::from(name).try_exists()?;
    }
    let read_identity = || -> Result<Option<serde_json::Value>> {
        let conn = Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_ONLY)
            .map_err(|error| cannot_read_project(database_path, error))?;
        conn.execute_batch("BEGIN DEFERRED TRANSACTION")?;
        let has_metadata: bool = conn.query_row(
            "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = 'project_metadata')",
            [], |row| row.get(0),
        ).map_err(|error| cannot_read_project(database_path, error))?;
        if !has_metadata {
            return Ok(None);
        }
        conn.query_row(
            "SELECT value FROM project_metadata WHERE key = ?1",
            [GAME_ROOT_IDENTITY],
            |row| row.get::<_, String>(0),
        )
        .optional()?
        .map(|value| serde_json::from_str(&value).map_err(LocustError::from))
        .transpose()
    };
    let identity = read_identity();
    if missing_sidecar {
        // As in Database::snapshot_existing, let SQLite's last-close locking
        // clean up empty sidecars created by a read-only WAL probe. Never
        // unlink files, migrate, or change journal settings. Active writers
        // retain their sidecars; unwritable sources simply skip cleanup.
        if let Ok(conn) =
            Connection::open_with_flags(database_path, OpenFlags::SQLITE_OPEN_READ_WRITE)
        {
            let _ = conn.pragma_query_value(None, "schema_version", |row| row.get::<_, i64>(0));
        }
    }
    identity_matches_game(database_path, identity?, game_root)
}

fn owned_saved_dbs_with(
    game_root: &Path,
    config_dir: &Path,
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<Vec<PathBuf>> {
    let existing = unique_existing_saved_dbs_with(
        &saved_project_db_candidates(game_root, config_dir),
        metadata,
    )?;
    let mut owned = Vec::new();
    for path in existing {
        if saved_db_belongs_to_game(&path, game_root)? {
            owned.push(path);
        }
    }
    Ok(owned)
}

/// Open-time discovery diagnostics share the existing warnings channel, but
/// are not saved as extraction failures: the skipped file may later be moved.
fn append_skipped_legacy_db_warning(
    warnings: &mut Vec<String>,
    game_root: &Path,
    selected_database: &Path,
) -> Result<()> {
    if let Some(parent) = game_root.parent() {
        let legacy = parent.join(format!(
            "{}{DB_SUFFIX}",
            sanitize_project_stem(&raw_project_name(game_root))
        ));
        if legacy.is_file()
            && !same_saved_db(&legacy, selected_database)
            && !project_stem_unambiguous(game_root)?
        {
            warnings.push(format!(
                "Skipped ambiguous legacy project database '{}'; open this .locust.db file explicitly to inspect older saved work.",
                legacy.display()
            ));
        }
    }
    Ok(())
}

fn foreign_project_db_error(path: &Path) -> LocustError {
    LocustError::IoError(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!("project database ownership does not match this game or is ambiguous: {}; open a .locust.db explicitly to inspect saved work", path.display()),
    ))
}

/// The saved project was made with another format (see
/// [`Database::merge_extraction`]). Opening it with this one would lose saved
/// work, so say how to get either outcome. The text says "engine", like the
/// desktop: that reads "format" next to "detect", which a folder name can hold,
/// as a failed detection.
fn other_engine_error(
    database_path: &Path,
    translations: usize,
    engine: &str,
    recorded: Option<&str>,
) -> LocustError {
    let before = match recorded {
        Some(recorded) => format!("This project was made with {recorded}: open the game with it"),
        None => "If you opened the game with another engine before, choose that one".to_string(),
    };
    LocustError::IoError(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "opening this game with the {engine} engine would lose {translations} saved \
             translation(s). Nothing was changed. {before}, or open the project file itself to \
             keep working on it: {}. To start over, close Locust and move that file first.",
            database_path.display()
        ),
    ))
}

fn same_saved_db(left: &Path, right: &Path) -> bool {
    if left == right {
        return true;
    }
    if let (Ok(a), Ok(b)) = (left.canonicalize(), right.canonicalize()) {
        if a == b {
            return true;
        }
        #[cfg(windows)]
        {
            if a.as_os_str().eq_ignore_ascii_case(b.as_os_str()) {
                return true;
            }
        }
    }
    match (std::fs::File::open(left), std::fs::File::open(right)) {
        (Ok(a), Ok(b)) => same_file(&a, &b),
        _ => false,
    }
}

/// Existing files among the candidate locations, collapsing same-file aliases
/// (canonical path, case folding on Windows, hard links).
/// Absent paths and non-files are skipped. Any other metadata I/O error is
/// returned so callers do not treat an unreadable saved DB as missing.
#[cfg(test)]
fn unique_existing_saved_dbs(candidates: &[PathBuf]) -> Result<Vec<PathBuf>> {
    unique_existing_saved_dbs_with(candidates, |path| std::fs::metadata(path))
}

fn unique_existing_saved_dbs_with(
    candidates: &[PathBuf],
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<Vec<PathBuf>> {
    let mut existing: Vec<PathBuf> = Vec::new();
    for candidate in candidates {
        let meta = match metadata(candidate) {
            Ok(meta) => meta,
            Err(err) if err.kind() == std::io::ErrorKind::NotFound => continue,
            Err(err) => {
                return Err(LocustError::IoError(std::io::Error::new(
                    err.kind(),
                    format!(
                        "cannot read project database candidate {}: {err}",
                        candidate.display()
                    ),
                )));
            }
        };
        if !meta.is_file() {
            continue;
        }
        if existing.iter().any(|seen| same_saved_db(seen, candidate)) {
            continue;
        }
        existing.push(candidate.clone());
    }
    Ok(existing)
}

fn ambiguous_saved_dbs_error(paths: &[PathBuf]) -> LocustError {
    let listed = paths
        .iter()
        .map(|p| p.display().to_string())
        .collect::<Vec<_>>()
        .join(", ");
    LocustError::IoError(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "multiple distinct project databases exist for this game ({listed}); open a .locust.db explicitly"
        ),
    ))
}

fn folder_open_db_path_with(
    game_root: &Path,
    config_dir: &Path,
    writable: impl Fn(&Path) -> bool,
) -> Result<PathBuf> {
    let existing = owned_saved_dbs_with(game_root, config_dir, |candidate| {
        std::fs::metadata(candidate)
    })?;
    match existing.as_slice() {
        [] => {
            let preferred = resolve_project_db_path_with(game_root, config_dir, writable);
            if !preferred.try_exists()? {
                return Ok(preferred);
            }
            // A foreign or ambiguous DB occupies the preferred hashed name.
            // Leave it intact and use the deterministic hashed profile name.
            let directory = config_dir.join("projects");
            let fallback = directory.join(project_db_filename(game_root, &directory, true));
            if fallback.try_exists()? {
                return Err(foreign_project_db_error(&fallback));
            }
            Ok(fallback)
        }
        [database_path] => Ok(database_path.clone()),
        _ => Err(ambiguous_saved_dbs_error(&existing)),
    }
}

/// A copy of the project database, made before a merge that can remove translated
/// rows, as after an update of the game. It is deleted again unless `finish` keeps it.
pub struct UpdateCopy(Option<PathBuf>);

impl UpdateCopy {
    pub fn before_merge(db: &Database, entries: &[StringEntry], complete: bool) -> Result<Self> {
        if !db.may_remove_translations(entries, complete)? {
            return Ok(Self(None));
        }
        let project = db.path();
        let name = project.file_name().unwrap_or_default().to_string_lossy();
        let stem = name
            .strip_suffix(DB_SUFFIX)
            .or_else(|| name.strip_suffix(".db"))
            .unwrap_or(&name);
        let time = chrono::Local::now().format("%Y%m%d-%H%M%S-%3f");
        let end = format!("-before-{time}{DB_SUFFIX}");
        // SQLite on Windows opens no path longer than MAX_PATH, with its side files.
        let folder = project.parent().unwrap_or(Path::new("")).to_string_lossy();
        let room = 251_usize.saturating_sub(folder.encode_utf16().count() + 1 + end.len());
        let stem: String = stem.chars().take(room.min(40)).collect();
        let copy = project.with_file_name(stem + &end);
        if let Err(error) = db.snapshot_to(&copy) {
            return Err(LocustError::Other(anyhow::anyhow!(
                "This version of the game has no place for some translated texts, and the \
                 project could not be saved to \"{}\" before they are removed: {error}",
                copy.display()
            )));
        }
        Ok(Self(Some(copy)))
    }

    /// Keeps the copy when the merge removed translated rows, and says where it is.
    pub fn finish(mut self, removed_translations: usize) -> Option<PathBuf> {
        if removed_translations == 0 {
            return None;
        }
        self.0.take()
    }
}

impl Drop for UpdateCopy {
    fn drop(&mut self) {
        if let Some(copy) = &self.0 {
            if let Err(error) = std::fs::remove_file(copy) {
                tracing::warn!(%error, copy = %copy.display(), "Cannot remove an unused copy");
            }
        }
    }
}

/// Detect, extract, and merge into the candidate DB before publishing it live.
/// Shared by the HTTP handler and the Tauri command.
pub fn open_project(
    db: &Database,
    registry: &FormatRegistry,
    raw_path: &Path,
    format_id: Option<&str>,
) -> Result<ProjectOpenOutcome> {
    open_project_with(
        db,
        registry,
        raw_path,
        format_id,
        &AppConfig::config_dir(),
        dir_is_writable,
    )
}

fn open_project_with(
    db: &Database,
    registry: &FormatRegistry,
    raw_path: &Path,
    format_id: Option<&str>,
    config_dir: &Path,
    writable: impl Fn(&Path) -> bool,
) -> Result<ProjectOpenOutcome> {
    if !raw_path.exists() {
        return Err(LocustError::ProjectNotFound(raw_path.display().to_string()));
    }

    let path = resolve_game_root(raw_path, registry);
    let plugin = source_plugin(registry, raw_path, &path, format_id)?;
    // Reuse saved work regardless of current writability, and reject ambiguity
    // before extraction or opening either candidate database for writing.
    let database_path = folder_open_db_path_with(&path, config_dir, writable)?;
    let mut open_warnings = Vec::new();
    append_skipped_legacy_db_warning(&mut open_warnings, &path, &database_path)?;
    let _source_lock = lock_game_source(&path)?;
    let existing = database_path.try_exists()?;
    let owned = |candidate: &Database, _: &[StringEntry]| {
        let identity = candidate.get_project_metadata(GAME_ROOT_IDENTITY)?;
        if existing && !identity_matches_game(&database_path, identity, &path)? {
            return Err(foreign_project_db_error(&database_path));
        }
        Ok(())
    };
    let game = (plugin, path.as_path());
    merge_game(db, registry, game, &database_path, open_warnings, owned)
}

/// Extract the game in `game` and merge it into the project at `database_path`,
/// which becomes the live one when all of it worked. `check` can refuse the merge.
/// The caller holds the source lock.
fn merge_game(
    db: &Database,
    registry: &FormatRegistry,
    game: (&dyn crate::extraction::FormatPlugin, &Path),
    database_path: &Path,
    open_warnings: Vec<String>,
    check: impl FnOnce(&Database, &[StringEntry]) -> Result<()>,
) -> Result<ProjectOpenOutcome> {
    let (plugin, path) = game;
    let format_id = plugin.id().to_string();
    let format_name = plugin.name().to_string();
    let supported_modes = plugin.supported_modes();
    let extraction = plugin.extract_with_diagnostics(path)?;
    let mut extraction_warnings = extraction.bounded_warnings();

    let candidate = Database::open(database_path)?;
    check(&candidate, &extraction.entries)?;
    follow_moved_game(&candidate, path)?;
    let copy = UpdateCopy::before_merge(&candidate, &extraction.entries, extraction.complete)?;
    let merge = match candidate.merge_extraction(
        &format_id,
        &extraction.entries,
        extraction.complete,
        false,
    )? {
        GuardedMerge::Merged(merge) => merge,
        GuardedMerge::Refused {
            translations,
            recorded,
        } => {
            let recorded = recorded.map(|id| match registry.get(&id) {
                Some(plugin) => plugin.name().to_string(),
                None => id,
            });
            return Err(other_engine_error(
                database_path,
                translations,
                &format_name,
                recorded.as_deref(),
            ));
        }
    };
    let project_copy = copy.finish(merge.removed_translations);
    extraction_warnings.extend(merge.pivot_warning());
    candidate.set_project_metadata(
        "extraction_warnings",
        &serde_json::json!(extraction_warnings),
    )?;
    candidate.set_project_metadata(
        GAME_ROOT_IDENTITY,
        &serde_json::json!(path_identity_key(path)),
    )?;
    let total_strings = candidate.get_stats()?.total;
    extraction_warnings.extend(open_warnings);

    let project_name = path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let outcome = ProjectOpenOutcome {
        format_id,
        format_name,
        total_strings,
        project_path: path.to_path_buf(),
        project_name,
        supported_modes,
        database_path: database_path.to_path_buf(),
        added: merge.added,
        updated: merge.updated,
        stale_source_reset: merge.stale_source_reset,
        removed: merge.removed,
        preserved_translations: merge.preserved_translations,
        extraction_warnings,
        project_copy,
    };
    db.replace_with(candidate);
    Ok(outcome)
}

/// A saved project, the game that it translates, and a new version of that game.
/// The new version may be in the folder of the old one.
pub struct GameUpdate<'a> {
    pub database_path: &'a Path,
    pub old_game: &'a Path,
    pub new_game: &'a Path,
    pub format_id: &'a str,
}

/// Go on translating with a new version of the game. A version in another folder
/// gets a copy of the project, so the one of the old version stays as it is.
pub fn update_project(
    db: &Database,
    registry: &FormatRegistry,
    update: &GameUpdate,
) -> Result<ProjectOpenOutcome> {
    update_project_with(
        db,
        registry,
        update,
        &AppConfig::config_dir(),
        dir_is_writable,
    )
}

fn update_project_with(
    db: &Database,
    registry: &FormatRegistry,
    update: &GameUpdate,
    config_dir: &Path,
    writable: impl Fn(&Path) -> bool,
) -> Result<ProjectOpenOutcome> {
    let new_game = update.new_game;
    if !new_game.exists() {
        return Err(LocustError::ProjectNotFound(new_game.display().to_string()));
    }
    let path = resolve_game_root(new_game, registry);
    let plugin = source_plugin(registry, new_game, &path, Some(update.format_id))?;
    probe_locust_project_db(update.database_path)?;
    // As the project recorded it; the folder may be gone.
    let old = update.old_game;
    let _source_lock = lock_game_source(&path)?;
    let game = (plugin, path.as_path());
    if paths_identical(old, &path) {
        let project = update.database_path;
        let updated = merge_game(db, registry, game, project, Vec::new(), |saved, entries| {
            refuse_injected_text(saved, entries, &path)?;
            refuse_other_game(saved, entries)
        })?;
        // A translated copy in another folder is of the version before.
        // The update is done, so this may not turn it into an error.
        if let Err(error) = db.forget_injections(Some(game_folder(&path))) {
            tracing::warn!("injections of the version before stay recorded: {error}");
        }
        return Ok(updated);
    }

    let project = folder_open_db_path_with(&path, config_dir, writable)?;
    // SQLite reads the log of another project into a new one with the same name.
    for suffix in ["", "-wal", "-journal"] {
        let mut file = project.as_os_str().to_os_string();
        file.push(suffix);
        let file = PathBuf::from(file);
        if file.try_exists()? {
            return Err(LocustError::IoError(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!(
                    "the new version already has a Locust project: \"{}\". Close Locust, move \
                     that file to another folder and update again",
                    file.display()
                ),
            )));
        }
    }
    if let Some(parent) = project.parent() {
        std::fs::create_dir_all(parent)?;
    }
    let take_over = |candidate: &Database, entries: &[StringEntry]| {
        refuse_injected_text(candidate, entries, &path)?;
        refuse_other_game(candidate, entries)?;
        // The folder of a selected file, which may be gone.
        let old = match old.parent() {
            Some(parent) if path.is_file() => parent,
            _ => old,
        };
        candidate.forget_open_run()?;
        let moved = moved_from(&saved_recordings(candidate)?, &path);
        candidate.forget_injections(moved.as_deref())?;
        candidate.relocate_rows(old, &std::path::absolute(game_folder(&path))?)
    };
    // Under a name of its own first, so a failed copy never touches another file.
    let copy = project.with_file_name(format!(".locust-update-{}", uuid::Uuid::new_v4()));
    let copied = Database::snapshot_existing(update.database_path, &copy)
        .and_then(|()| Ok(std::fs::rename(&copy, &project)?));
    if let Err(error) = copied {
        let _ = std::fs::remove_file(&copy);
        return Err(error);
    }
    let updated = merge_game(db, registry, game, &project, Vec::new(), take_over);
    if updated.is_err() {
        for suffix in ["", "-wal", "-shm", "-journal"] {
            let mut file = project.as_os_str().to_os_string();
            file.push(suffix);
            let _ = std::fs::remove_file(file);
        }
    }
    updated
}

/// Extraction would take the texts of an installed patch for those of the game, and
/// reset the translations of a saved project. `text_files` are those of the extraction:
/// a patch can also have fonts, or files next to the ones of the game.
pub fn refuse_patched_game<'a>(
    path: &Path,
    text_files: impl IntoIterator<Item = &'a Path>,
) -> Result<()> {
    let store = crate::patch::PatchStore::new(game_folder(path));
    // By name, with the archives that hold them.
    let mut named: std::collections::HashMap<_, std::collections::HashSet<PathBuf>> =
        Default::default();
    for file in text_files {
        for path in output_key(file).ancestors() {
            if let Some(name) = path.file_name() {
                let paths = named.entry(name.to_owned()).or_default();
                paths.insert(path.to_owned());
            }
        }
    }
    let has_text = |file: &Path| {
        let file = output_key(file);
        let paths = file.file_name().and_then(|name| named.get(name));
        paths.is_some_and(|paths| paths.iter().any(|path| path.ends_with(&file)))
    };
    let Some(file) = store.patched_file(has_text)? else {
        return Ok(());
    };
    Err(LocustError::IoError(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "a Locust patch is installed in this game: \"{file}\" is the file of the patch, not \
             the original one. Its texts would become the source texts of the project, and the \
             saved translations would go back to pending. Undo the patch first, or choose a \
             clean copy of the game"
        ),
    )))
}

/// The text that an injection wrote must not become the text of the game. After an
/// update in the same folder, some files can still be the translated ones, and a
/// folder can be a copy of the translated game.
fn refuse_injected_text(project: &Database, entries: &[StringEntry], path: &Path) -> Result<()> {
    refuse_patched_game(path, entries.iter().map(|entry| entry.file_path.as_path()))?;
    let folder = game_folder(path);
    let files: std::collections::HashSet<&Path> = entries
        .iter()
        .map(|entry| entry.file_path.as_path())
        .collect();
    let sources: Vec<PathBuf> = files
        .into_iter()
        .map(|file| output_key(file.strip_prefix(folder).unwrap_or(file)))
        .collect();
    // An archive holds the files that its rows name.
    let has_text = |file: &Path| {
        let file = output_key(file);
        sources.iter().any(|source| source.starts_with(&file))
    };
    let recordings = saved_recordings(project)?;
    match injected_file_in_place(path, &recordings, has_text)? {
        None => Ok(()),
        Some(file) => Err(LocustError::IoError(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            format!(
                "a file of this folder still has the translation that Locust wrote: \"{file}\". \
                 Choose a clean copy of the new version. Nothing was changed"
            ),
        ))),
    }
}

fn saved_recordings(db: &Database) -> Result<Vec<crate::database::InjectionRecording>> {
    let mut recordings = Vec::new();
    for lang in db.list_recorded_langs()? {
        recordings.extend(db.get_injection(lang.as_deref())?);
    }
    Ok(recordings)
}

/// A folder chosen by mistake must not take the translations of another game. A
/// new version still has many of the texts. Rows of a pivot project hold another
/// language than the game; their merge has its own check.
fn refuse_other_game(project: &Database, entries: &[StringEntry]) -> Result<()> {
    let texts: std::collections::HashSet<&str> =
        entries.iter().map(|entry| entry.source.as_str()).collect();
    let mut translated = 0_usize;
    let mut found = 0_usize;
    for row in project.get_entries(&EntryFilter::default())? {
        if row.translation.is_some() && !row.metadata.contains_key(INJECTION_SOURCE_METADATA_KEY) {
            translated += 1;
            found += usize::from(texts.contains(row.source.as_str()));
        }
    }
    if translated == 0 || found * 20 >= translated {
        return Ok(());
    }
    Err(LocustError::IoError(std::io::Error::new(
        std::io::ErrorKind::InvalidInput,
        format!(
            "this is not a version of the same game: {found} of the {translated} translated \
             texts are in it. Nothing was changed"
        ),
    )))
}

fn not_a_locust_db(path: &Path) -> LocustError {
    LocustError::IoError(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        format!("not a Locust project database: {}", path.display()),
    ))
}

/// SQLite says what is wrong with the file: only a file of another kind is not a
/// project. One that is in use, offline or damaged can still have saved work.
fn cannot_read_project(path: &Path, error: rusqlite::Error) -> LocustError {
    match error.sqlite_error_code() {
        None | Some(rusqlite::ErrorCode::NotADatabase) => not_a_locust_db(path),
        Some(_) => LocustError::IoError(std::io::Error::other(format!(
            "cannot read the project \"{}\": {error}",
            path.display()
        ))),
    }
}

/// Read-only check that `path` is an existing Locust project database.
/// Does not create, migrate, or write. Returns the `strings` row count.
fn probe_locust_project_db(path: &Path) -> Result<usize> {
    if !path.exists() {
        return Err(LocustError::ProjectNotFound(path.display().to_string()));
    }
    if !path.is_file() {
        return Err(not_a_locust_db(path));
    }

    let conn = Connection::open_with_flags(path, OpenFlags::SQLITE_OPEN_READ_ONLY)
        .map_err(|error| cannot_read_project(path, error))?;

    let has_strings: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'strings'",
            [],
            |row| row.get(0),
        )
        .map_err(|error| cannot_read_project(path, error))?;
    if has_strings == 0 {
        return Err(not_a_locust_db(path));
    }

    let cols: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM pragma_table_info('strings')
             WHERE name IN ('id', 'source', 'translation', 'status', 'file_path')",
            [],
            |row| row.get(0),
        )
        .map_err(|error| cannot_read_project(path, error))?;
    if cols < 5 {
        return Err(not_a_locust_db(path));
    }

    let count: i64 = conn
        .query_row("SELECT COUNT(*) FROM strings", [], |row| row.get(0))
        .map_err(|error| cannot_read_project(path, error))?;
    Ok(count as usize)
}

/// Reopen an existing project database without extracting or merging.
/// Shared by HTTP `POST /api/project/open-db` and the Tauri `open_project_db`
/// command. Merge counters on the shared [`ProjectOpenOutcome`] are zero.
pub fn open_project_db(
    db: &Database,
    registry: &FormatRegistry,
    database_path: &Path,
    game_path: &Path,
    format_id: &str,
) -> Result<ProjectOpenOutcome> {
    source_plugin(registry, game_path, game_path, Some(format_id))?;

    let total_strings = probe_locust_project_db(database_path)?;
    // Offline database editing remains available when its game was moved.
    let _source_lock = game_path
        .exists()
        .then(|| lock_saved_game(game_path))
        .transpose()?;
    open_project_db_under_lock(
        db,
        registry,
        database_path,
        game_path,
        format_id,
        total_strings,
        SavedProjectOpen::Explicit,
    )
}

enum SavedProjectOpen {
    Explicit,
    Discovered,
    Verified(Vec<String>),
}

fn open_project_db_under_lock(
    db: &Database,
    registry: &FormatRegistry,
    database_path: &Path,
    game_path: &Path,
    format_id: &str,
    total_strings: usize,
    saved: SavedProjectOpen,
) -> Result<ProjectOpenOutcome> {
    let plugin = registry
        .get(format_id)
        .ok_or_else(|| LocustError::UnsupportedFormat(format!("Unknown format: {format_id}")))?;
    plugin.validate_source(game_path)?;
    let candidate = Database::open(database_path)?;
    let automatic = !matches!(&saved, SavedProjectOpen::Explicit);
    // Initialize legacy schemas before reading metadata, but finish warning
    // validation before claiming ownership or publishing the live connection.
    let mut extraction_warnings = match saved {
        SavedProjectOpen::Verified(warnings) => warnings,
        _ => saved_extraction_warnings(&candidate)?,
    };
    if automatic {
        if !identity_matches_game(
            database_path,
            candidate.get_project_metadata(GAME_ROOT_IDENTITY)?,
            game_path,
        )? {
            return Err(foreign_project_db_error(database_path));
        }
        append_skipped_legacy_db_warning(&mut extraction_warnings, game_path, database_path)?;
        candidate.set_project_metadata(
            GAME_ROOT_IDENTITY,
            &serde_json::json!(path_identity_key(game_path)),
        )?;
    }

    follow_moved_game(&candidate, game_path)?;

    let project_name = game_path
        .file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .to_string();

    let outcome = ProjectOpenOutcome {
        format_id: plugin.id().to_string(),
        format_name: plugin.name().to_string(),
        total_strings,
        project_path: game_path.to_path_buf(),
        project_name,
        supported_modes: plugin.supported_modes(),
        database_path: database_path.to_path_buf(),
        added: 0,
        updated: 0,
        stale_source_reset: 0,
        removed: 0,
        preserved_translations: 0,
        project_copy: None,
        extraction_warnings,
    };
    db.replace_with(candidate);
    Ok(outcome)
}

/// Reopen a legacy recent that has a game path but no saved `database_path`.
/// Prefers an existing validated project DB at the adjacent or profile-fallback
/// location (no writability probe) and does not extract or merge. Missing saved
/// DB falls through to ordinary [`open_project`]. Distinct existing candidates
/// are never chosen arbitrarily.
pub fn open_recent_project(
    db: &Database,
    registry: &FormatRegistry,
    raw_path: &Path,
    format_id: Option<&str>,
) -> Result<ProjectOpenOutcome> {
    open_recent_project_with(db, registry, raw_path, format_id, &AppConfig::config_dir())
}

fn open_recent_project_with(
    db: &Database,
    registry: &FormatRegistry,
    raw_path: &Path,
    format_id: Option<&str>,
    config_dir: &Path,
) -> Result<ProjectOpenOutcome> {
    open_recent_project_with_metadata(db, registry, raw_path, format_id, config_dir, |path| {
        std::fs::metadata(path)
    })
}

fn open_recent_project_with_metadata(
    db: &Database,
    registry: &FormatRegistry,
    raw_path: &Path,
    format_id: Option<&str>,
    config_dir: &Path,
    metadata: impl Fn(&Path) -> std::io::Result<std::fs::Metadata>,
) -> Result<ProjectOpenOutcome> {
    if !raw_path.exists() {
        return Err(LocustError::ProjectNotFound(raw_path.display().to_string()));
    }

    let path = resolve_game_root(raw_path, registry);
    if format_id.is_some() || registry.detect(&path).is_some() {
        source_plugin(registry, raw_path, &path, format_id)?;
    }
    let existing = owned_saved_dbs_with(&path, config_dir, metadata)?;
    match existing.as_slice() {
        [] => open_project_with(
            db,
            registry,
            raw_path,
            format_id,
            config_dir,
            dir_is_writable,
        ),
        [database_path] => {
            let plugin = if let Some(fid) = format_id {
                registry.get(fid).ok_or_else(|| {
                    LocustError::UnsupportedFormat(format!("Unknown format: {fid}"))
                })?
            } else {
                registry.detect(&path).ok_or_else(|| {
                    LocustError::UnsupportedFormat("format not detected".to_string())
                })?
            };
            let _source_lock = lock_game_source(&path)?;
            let total = probe_locust_project_db(database_path)?;
            open_project_db_under_lock(
                db,
                registry,
                database_path,
                &path,
                plugin.id(),
                total,
                SavedProjectOpen::Discovered,
            )
        }
        _ => Err(ambiguous_saved_dbs_error(&existing)),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extraction::{FormatPlugin, InjectionReport};
    use crate::models::{StringEntry, StringStatus};

    struct TsvPlugin;

    impl FormatPlugin for TsvPlugin {
        fn id(&self) -> &str {
            "tsv-test"
        }
        fn name(&self) -> &str {
            "TSV Test"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".tsv"]
        }
        fn detect(&self, path: &Path) -> bool {
            path.join("extract.tsv").is_file()
        }
        fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
            let text = std::fs::read_to_string(path.join("extract.tsv"))?;
            let mut out = Vec::new();
            for line in text.lines() {
                let line = line.trim();
                if line.is_empty() {
                    continue;
                }
                let (id, source) = line.split_once('\t').unwrap_or((line, line));
                out.push(StringEntry::new(id, source, path.join("extract.tsv")));
            }
            if path.join("unread-container").exists() {
                for entry in &mut out {
                    entry.metadata.insert(
                        "iostore_unread_containers".into(),
                        serde_json::json!(["extra.utoc: encrypted"]),
                    );
                }
            }
            Ok(out)
        }
        fn inject(&self, _path: &Path, _entries: &[StringEntry]) -> Result<InjectionReport> {
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 0,
                strings_written: 0,
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: Vec::new(),
            })
        }
    }

    fn registry() -> FormatRegistry {
        let mut reg = FormatRegistry::new();
        reg.register(Box::new(TsvPlugin));
        reg
    }

    fn w10_game(parent: &Path, name: &str, rows: &str) -> PathBuf {
        let game = parent.join(name);
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("extract.tsv"), rows).unwrap();
        game
    }

    #[tokio::test]
    async fn w10_colliding_project_names_preserve_both_games_in_either_order() {
        for reverse in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let config = fixture.path().join("config");
            let a = w10_game(fixture.path(), "Game", "hero\tHello");
            let b = w10_game(fixture.path(), "_Game", "villain\tEvil");
            let games = if reverse { [&b, &a] } else { [&a, &b] };
            let live = Database::open_in_memory().unwrap();
            let reg = registry();
            let mut saved = Vec::new();
            for game in games {
                let out = open_project_with(&live, &reg, game, None, &config, |_| true).unwrap();
                let id = if game == &a { "hero" } else { "villain" };
                live.save_translation(id, "Traducido", "manual")
                    .await
                    .unwrap();
                live.update_entry_status(id, StringStatus::Approved)
                    .await
                    .unwrap();
                assert_eq!(out.database_path.parent(), Some(fixture.path()));
                assert_eq!(
                    out.database_path.file_name().unwrap().to_str().unwrap(),
                    format!("Game-{}.locust.db", short_path_hash(game)),
                    "both colliding names must use a path hash"
                );
                saved.push((game, out.database_path, id));
            }
            assert_ne!(
                saved[0].1, saved[1].1,
                "sibling games must own distinct DBs"
            );
            for (game, db_path, id) in &saved {
                let before = Database::read_project_snapshot(db_path).unwrap();
                let identity = before.get_project_metadata("game_root_identity").unwrap();
                assert!(identity.is_some(), "new projects must record ownership");
                drop(before);
                let out = open_project_with(&live, &reg, game, None, &config, |_| true).unwrap();
                assert_eq!(&out.database_path, db_path);
                assert_eq!(out.removed, 0);
                assert_eq!(out.total_strings, 1);
                let row = live.get_entry(id).unwrap().unwrap();
                assert_eq!(row.translation.as_deref(), Some("Traducido"));
                assert_eq!(row.status, StringStatus::Approved);
                assert_eq!(
                    live.get_project_metadata("game_root_identity").unwrap(),
                    identity
                );
                let recent = open_recent_project_with(&live, &reg, game, None, &config).unwrap();
                assert_eq!(&recent.database_path, db_path);
            }
        }
    }

    /// Reads the same folder as `TsvPlugin` with row ids of its own, like a
    /// second engine that also accepts the game.
    struct OtherFormatPlugin;

    impl FormatPlugin for OtherFormatPlugin {
        fn id(&self) -> &str {
            "other-test"
        }
        fn name(&self) -> &str {
            "Other Test"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".other"]
        }
        fn detect(&self, _path: &Path) -> bool {
            false
        }
        fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
            let text = std::fs::read_to_string(path.join("extract.other")).unwrap_or_default();
            Ok(text
                .lines()
                .map(|line| StringEntry::new(format!("other:{line}"), line, path.to_path_buf()))
                .collect())
        }
        fn inject(&self, _path: &Path, _entries: &[StringEntry]) -> Result<InjectionReport> {
            unreachable!("this format only extracts")
        }
    }

    #[tokio::test]
    async fn opening_a_game_as_another_format_never_deletes_saved_translations() {
        let mut reg = registry();
        reg.register(Box::new(OtherFormatPlugin));
        // The other format finds nothing here, or only text the project never saw.
        for other_rows in ["", "Menu\n"] {
            let fixture = tempfile::tempdir().unwrap();
            let config = fixture.path().join("config");
            let game = w10_game(fixture.path(), "Game", "hero\tHello\nmage\tSpell");
            std::fs::write(game.join("extract.other"), other_rows).unwrap();
            let live = Database::open_in_memory().unwrap();
            let open = |format| open_project_with(&live, &reg, &game, format, &config, |_| true);
            let first = open(None).unwrap();

            // Without translations there is nothing to lose: a wrong first choice
            // of format is corrected by opening the game again.
            assert_eq!(open(Some("other-test")).unwrap().removed, 2);
            assert_eq!(open(None).unwrap().added, 2);

            live.save_translation("hero", "Hola", "manual")
                .await
                .unwrap();
            live.update_entry_status("hero", StringStatus::Approved)
                .await
                .unwrap();
            let error = open(Some("other-test")).unwrap_err().to_string();
            assert!(error.contains("1 saved translation(s)"), "{error}");
            let wrong = error.find("Other Test").unwrap();
            let right = error.find(&first.format_name).unwrap();
            assert!(wrong < right, "{error}");
            let database = first.database_path.display().to_string();
            assert!(error.contains(&database), "{error}");
            // The desktop reads "detect" and "format" as a failed detection, and
            // the folder name can bring the first one.
            let message = error.replace(&database, "");
            assert!(!message.contains("format"), "{error}");

            // The live project and the file on disk keep every row.
            let saved = Database::read_project_snapshot(&first.database_path).unwrap();
            for db in [&live, &saved] {
                assert_eq!(db.get_stats().unwrap().total, 2);
                let hero = db.get_entry("hero").unwrap().unwrap();
                assert_eq!(hero.translation.as_deref(), Some("Hola"));
                assert_eq!(hero.status, StringStatus::Approved);
            }
            assert_eq!(open(None).unwrap().preserved_translations, 1);
        }
    }

    #[tokio::test]
    async fn an_update_that_removes_translated_rows_keeps_a_copy_of_the_project() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let game = w10_game(fixture.path(), "Game", "hero\tHello\nmage\tSpell");
        let live = Database::open_in_memory().unwrap();
        let open = || open_project_with(&live, &registry(), &game, None, &config, |_| true);
        let databases = || {
            let files = std::fs::read_dir(fixture.path()).unwrap();
            let names = files.map(|file| file.unwrap().file_name().into_string().unwrap());
            names.filter(|name| name.ends_with(DB_SUFFIX)).count()
        };
        open().unwrap();

        // A row without a translation is nothing to lose, and nothing else changes.
        std::fs::write(game.join("extract.tsv"), "hero\tHello\nnew\tNew").unwrap();
        let out = open().unwrap();
        assert_eq!((out.removed, out.project_copy), (1, None));
        live.save_translation("hero", "Hola", "manual")
            .await
            .unwrap();
        assert_eq!(open().unwrap().project_copy, None);
        assert_eq!(databases(), 1);

        std::fs::write(game.join("extract.tsv"), "new\tNew").unwrap();
        let out = open().unwrap();
        assert_eq!(out.removed, 1);
        assert!(out.extraction_warnings.is_empty());
        let copy = Database::read_project_snapshot(&out.project_copy.unwrap()).unwrap();
        let hero = copy.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.translation.as_deref(), Some("Hola"));

        // The next time there is nothing to report, and the project is found again.
        assert_eq!(open().unwrap().project_copy, None);
        assert_eq!(databases(), 2);
    }

    #[tokio::test]
    async fn w10_moved_unambiguous_project_reuses_adjacent_db_and_restamps_identity() {
        for recent in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let config = fixture.path().join("config");
            let original = fixture.path().join("original");
            std::fs::create_dir(&original).unwrap();
            let game = w10_game(&original, "Game", "hero\tHello");
            let live = Database::open_in_memory().unwrap();
            let reg = registry();
            let first = open_project_with(&live, &reg, &game, None, &config, |_| true).unwrap();
            assert_eq!(first.database_path, original.join("Game.locust.db"));
            live.save_translation("hero", "Hola", "manual")
                .await
                .unwrap();
            live.update_entry_status("hero", StringStatus::Approved)
                .await
                .unwrap();
            let old_identity = live.get_project_metadata(GAME_ROOT_IDENTITY).unwrap();
            drop(live);

            let moved = fixture.path().join("moved");
            std::fs::rename(&original, &moved).unwrap();
            let game = moved.join("Game");
            let live = Database::open_in_memory().unwrap();
            let reopened = if recent {
                open_recent_project_with(&live, &reg, &game, None, &config).unwrap()
            } else {
                open_project_with(&live, &reg, &game, None, &config, |_| true).unwrap()
            };
            assert_eq!(reopened.database_path, moved.join("Game.locust.db"));
            assert_eq!(reopened.total_strings, 1);
            let row = live.get_entry("hero").unwrap().unwrap();
            assert_eq!(row.source, "Hello");
            assert_eq!(row.translation.as_deref(), Some("Hola"));
            assert_eq!(row.status, StringStatus::Approved);
            let identity = live.get_project_metadata(GAME_ROOT_IDENTITY).unwrap();
            assert_ne!(identity, old_identity);
            assert_eq!(identity, Some(serde_json::json!(path_identity_key(&game))));
            let reopened = open_project_with(&live, &reg, &game, None, &config, |_| true).unwrap();
            assert_eq!(reopened.database_path, moved.join("Game.locust.db"));
            assert_eq!(reopened.preserved_translations, 1);
        }
    }

    #[test]
    fn w10_ambiguous_plain_legacy_db_is_preserved_for_both_names() {
        for (name, sibling) in [("Game", true), ("_Game", true), ("_Game", false)] {
            for stamped in [false, true] {
                let fixture = tempfile::tempdir().unwrap();
                let config = fixture.path().join("config");
                let game = w10_game(fixture.path(), name, "hero\tHello");
                if sibling {
                    let other = if name == "Game" { "_Game" } else { "Game" };
                    w10_game(fixture.path(), other, "villain\tEvil");
                }
                let game = &game;
                let legacy = fixture.path().join("Game.locust.db");
                save_folder_translation(&legacy, game);
                if stamped {
                    Database::open(&legacy)
                        .unwrap()
                        .set_project_metadata(
                            GAME_ROOT_IDENTITY,
                            &serde_json::json!(path_identity_key(game)),
                        )
                        .unwrap();
                }
                let before = std::fs::read(&legacy).unwrap();
                let live = Database::open_in_memory().unwrap();
                let out =
                    open_project_with(&live, &registry(), game, None, &config, |_| true).unwrap();
                assert_eq!(
                    out.database_path,
                    fixture
                        .path()
                        .join(format!("Game-{}.locust.db", short_path_hash(game)))
                );
                assert_eq!(std::fs::read(&legacy).unwrap(), before);
                assert_eq!(out.preserved_translations, 0);
                let expected = format!("Skipped ambiguous legacy project database '{}'; open this .locust.db file explicitly to inspect older saved work.", legacy.display());
                assert_eq!(
                    out.extraction_warnings.as_slice(),
                    std::slice::from_ref(&expected)
                );
                let reopened =
                    open_project_with(&live, &registry(), game, None, &config, |_| true).unwrap();
                assert_eq!(
                    reopened.extraction_warnings.as_slice(),
                    std::slice::from_ref(&expected)
                );
                assert!(
                    saved_extraction_warnings(&live).unwrap().is_empty(),
                    "open warnings must not become stale extraction metadata"
                );
                let recent =
                    open_recent_project_with(&live, &registry(), game, None, &config).unwrap();
                assert_eq!(recent.extraction_warnings, [expected]);
                let explicit =
                    open_project_db(&live, &registry(), &legacy, game, "tsv-test").unwrap();
                assert!(
                    explicit.extraction_warnings.is_empty(),
                    "explicit selection does not skip the legacy DB"
                );
            }
        }
    }

    async fn w10_long_project_name(name: &str) {
        for writable in [true, false] {
            let fixture = tempfile::tempdir().unwrap();
            let config = fixture.path().join("profile");
            let game = w10_game(fixture.path(), name, "hero\tHello");
            let path = resolve_project_db_path_with(&game, &config, |_| writable);
            let component = path.file_name().unwrap().to_str().unwrap();
            assert!(
                component.len() + 4 <= 255,
                "UTF-8 plus SQLite sidecar suffix: {}",
                component.len()
            );
            assert!(
                component.encode_utf16().count() + 4 <= 255,
                "UTF-16 component limit"
            );
            assert_eq!(
                path,
                resolve_project_db_path_with(&game, &config, |_| writable)
            );
            if writable {
                assert_eq!(path.parent().unwrap(), fixture.path());
            } else {
                assert_eq!(path.parent().unwrap(), config.join("projects"));
            }
            let live = Database::open_in_memory().unwrap();
            let reg = registry();
            let first = open_project_with(&live, &reg, &game, None, &config, |_| writable).unwrap();
            assert_eq!(first.database_path, path);
            live.save_translation("hero", "Hola", "manual")
                .await
                .unwrap();
            let second =
                open_project_with(&live, &reg, &game, None, &config, |_| !writable).unwrap();
            assert_eq!(
                second.database_path, path,
                "existing DB wins over current writability"
            );
            assert_eq!(second.preserved_translations, 1);
            assert_eq!(
                live.get_entry("hero")
                    .unwrap()
                    .unwrap()
                    .translation
                    .as_deref(),
                Some("Hola")
            );
        }
    }

    #[tokio::test]
    async fn w10_long_ascii_project_names_fit_and_reopen() {
        w10_long_project_name(&"a".repeat(250)).await;
    }

    #[tokio::test]
    async fn w10_long_unicode_project_names_fit_and_reopen() {
        // 250 UTF-8 bytes and 84 UTF-16 units: valid on Windows and Unix.
        w10_long_project_name(&format!("{}a", "界".repeat(83))).await;
        #[cfg(windows)]
        w10_long_project_name(&"界".repeat(250)).await;
    }

    #[test]
    fn w10_legacy_unambiguous_project_names_are_claimed_in_place() {
        for name in ["Game", "My Game", "日本語"] {
            for fallback in [false, true] {
                let fixture = tempfile::tempdir().unwrap();
                let config = fixture.path().join("config");
                let game = w10_game(fixture.path(), name, "hero\tHello");
                let stem = sanitize_project_stem(name);
                let legacy = if fallback {
                    config
                        .join("projects")
                        .join(format!("{stem}-{}.locust.db", short_path_hash(&game)))
                } else {
                    fixture.path().join(format!("{stem}.locust.db"))
                };
                save_folder_translation(&legacy, &game);
                let live = Database::open_in_memory().unwrap();
                let reg = registry();
                let out = open_project_with(&live, &reg, &game, None, &config, |_| true).unwrap();
                assert_eq!(out.database_path, legacy);
                assert_eq!(out.preserved_translations, 1);
                assert!(
                    out.extraction_warnings.is_empty(),
                    "unambiguous legacy DBs need no warning"
                );
                let identity = live.get_project_metadata("game_root_identity").unwrap();
                assert!(
                    identity.is_some(),
                    "a safely adopted legacy DB must record ownership"
                );
                let out = open_project_with(&live, &reg, &game, None, &config, |_| false).unwrap();
                assert_eq!(out.database_path, legacy);
                assert_eq!(
                    live.get_project_metadata("game_root_identity").unwrap(),
                    identity
                );
            }
        }
    }

    #[test]
    fn w10_recent_legacy_db_without_metadata_is_claimed_without_extraction() {
        let fixture = tempfile::tempdir().unwrap();
        let game = w10_game(fixture.path(), "Game", "hero\tChanged");
        let legacy = fixture.path().join("Game.locust.db");
        save_folder_translation(&legacy, &game);
        Connection::open(&legacy)
            .unwrap()
            .execute_batch("DROP TABLE project_metadata")
            .unwrap();
        let live = Database::open_in_memory().unwrap();
        let out = open_recent_project_with(
            &live,
            &panic_extract_registry(),
            &game,
            Some("tsv-no-extract"),
            &fixture.path().join("config"),
        )
        .unwrap();
        assert_eq!(out.database_path, legacy);
        let hero = live.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.source, "Hello");
        assert_eq!(hero.translation.as_deref(), Some("Hola"));
        assert_eq!(hero.status, StringStatus::Approved);
        assert!(live
            .get_project_metadata("game_root_identity")
            .unwrap()
            .is_some());
    }

    #[test]
    fn w10_ambiguous_legacy_db_is_preserved_and_new_name_is_used() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let a = w10_game(fixture.path(), "Game", "hero\tHello");
        let b = w10_game(fixture.path(), "_Game", "villain\tEvil");
        let legacy = fixture.path().join("Game.locust.db");
        save_folder_translation(&legacy, &a);
        let before = std::fs::read(&legacy).unwrap();
        let live = Database::open_in_memory().unwrap();
        let out = open_project_with(&live, &registry(), &b, None, &config, |_| true).unwrap();
        assert_ne!(out.database_path, legacy);
        assert!(live.get_entry("hero").unwrap().is_none());
        assert!(live.get_entry("villain").unwrap().is_some());
        assert_eq!(std::fs::read(&legacy).unwrap(), before);
        let saved = Database::read_project_snapshot(&legacy).unwrap();
        assert_eq!(
            saved
                .get_entry("hero")
                .unwrap()
                .unwrap()
                .translation
                .as_deref(),
            Some("Hola")
        );
        assert_eq!(
            saved.get_project_metadata("game_root_identity").unwrap(),
            None
        );
    }

    #[test]
    fn a_project_that_cannot_be_read_is_not_called_another_file() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("Game.locust.db");
        let db = Database::open(&path).unwrap();
        let rows: Vec<_> = (0..400)
            .map(|row| StringEntry::new(format!("row {row}"), "Hello".repeat(20), "a.txt".into()))
            .collect();
        db.save_entries(&rows).unwrap();
        drop(db);
        assert_eq!(probe_locust_project_db(&path).unwrap(), 400);

        // Another program holds it.
        let other = Connection::open(&path).unwrap();
        other
            .execute_batch(
                "PRAGMA locking_mode = EXCLUSIVE; BEGIN EXCLUSIVE; CREATE TABLE extra (id); COMMIT;",
            )
            .unwrap();
        let busy = probe_locust_project_db(&path).unwrap_err().to_string();
        assert!(busy.contains("cannot read the project"), "{busy}");
        assert!(busy.contains("is locked"), "{busy}");
        drop(other);

        let mut bytes = std::fs::read(&path).unwrap();
        bytes[100..].fill(0xAA);
        std::fs::write(&path, bytes).unwrap();
        let damaged = probe_locust_project_db(&path).unwrap_err().to_string();
        assert!(damaged.contains("malformed"), "{damaged}");

        std::fs::write(&path, "a text file".repeat(100)).unwrap();
        let wrong = probe_locust_project_db(&path).unwrap_err().to_string();
        assert!(wrong.contains("not a Locust project database"), "{wrong}");
    }

    #[test]
    fn w10_ambiguous_invalid_legacy_db_still_reports_corruption() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let game = w10_game(fixture.path(), "_Game", "hero\tMust not extract");
        let legacy = fixture.path().join("Game.locust.db");
        let invalid = b"not-a-sqlite-database";
        std::fs::write(&legacy, invalid).unwrap();
        let live = Database::open_in_memory().unwrap();
        let error = open_recent_project_with(&live, &registry(), &game, None, &config).unwrap_err();
        assert!(
            error.to_string().contains("not a Locust project database"),
            "{error}"
        );
        assert_eq!(live.path(), PathBuf::from(":memory:"));
        assert_eq!(std::fs::read(&legacy).unwrap(), invalid);
    }

    #[test]
    fn w10_foreign_owned_hashed_db_is_never_adopted() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let a = w10_game(fixture.path(), "Game", "hero\tHello");
        let b = w10_game(fixture.path(), "_Other", "villain\tEvil");
        let live = Database::open_in_memory().unwrap();
        let reg = registry();
        let first = open_project_with(&live, &reg, &a, None, &config, |_| true).unwrap();
        drop(live);
        let foreign = resolve_project_db_path_with(&b, &config, |_| true);
        std::fs::copy(&first.database_path, &foreign).unwrap();
        let before = std::fs::read(&foreign).unwrap();
        let live = Database::open_in_memory().unwrap();
        let out = open_project_with(&live, &reg, &b, None, &config, |_| true).unwrap();
        assert_ne!(out.database_path, foreign);
        assert_eq!(std::fs::read(&foreign).unwrap(), before);
        let reopened = open_project_with(&live, &reg, &b, None, &config, |_| true).unwrap();
        assert_eq!(reopened.database_path, out.database_path);
        let recent = open_recent_project_with(&live, &reg, &b, None, &config).unwrap();
        assert_eq!(recent.database_path, out.database_path);
    }

    async fn assert_failed_saved_open_keeps_live_database(open_path: &str) {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("candidate");
        if open_path != "open-db" {
            std::fs::create_dir(&game).unwrap();
            std::fs::write(game.join("extract.tsv"), "hero\tCandidate").unwrap();
        }
        let path_a = fixture.path().join("previous.locust.db");
        let path_b = fixture.path().join("candidate.locust.db");
        let previous = Database::open(&path_a).unwrap();
        previous
            .save_entries(&[StringEntry::new("hero", "Previous", "extract.tsv".into())])
            .unwrap();
        drop(previous);
        let candidate = Database::open(&path_b).unwrap();
        candidate
            .save_entries(&[StringEntry::new("hero", "Candidate", "extract.tsv".into())])
            .unwrap();
        candidate
            .set_project_metadata("extraction_warnings", &serde_json::json!(42))
            .unwrap();
        let candidate_row = serde_json::to_value(candidate.get_entry("hero").unwrap()).unwrap();
        drop(candidate);
        let candidate_bytes = std::fs::read(&path_b).unwrap();

        let live = Database::open_in_memory().unwrap();
        let reg = registry();
        open_project_db(
            &live,
            &reg,
            &path_a,
            &fixture.path().join("moved"),
            "tsv-test",
        )
        .unwrap();
        let error = match open_path {
            "open-db" => open_project_db(&live, &reg, &path_b, &game, "tsv-test"),
            "recent" => open_recent_project_with(
                &live,
                &reg,
                &game,
                Some("tsv-test"),
                &fixture.path().join("config"),
            ),
            "resume" => open_verified_saved_project(&live, &reg, &path_b, &game, "tsv-test"),
            _ => unreachable!(),
        }
        .unwrap_err();
        assert!(error.to_string().contains("expected a sequence"), "{error}");
        live.save_translation("hero", "Edited after failure", "manual")
            .await
            .unwrap();

        let previous = Database::read_project_snapshot(&path_a).unwrap();
        assert_eq!(
            previous
                .get_entry("hero")
                .unwrap()
                .unwrap()
                .translation
                .as_deref(),
            Some("Edited after failure"),
            "a write after failed {open_path} must still reach the previous project"
        );
        assert_eq!(live.path(), path_a);
        let candidate = Database::read_project_snapshot(&path_b).unwrap();
        assert_eq!(
            serde_json::to_value(candidate.get_entry("hero").unwrap()).unwrap(),
            candidate_row
        );
        assert_eq!(std::fs::read(&path_b).unwrap(), candidate_bytes);
    }

    #[tokio::test]
    async fn failed_open_db_keeps_live_database() {
        assert_failed_saved_open_keeps_live_database("open-db").await;
    }

    #[tokio::test]
    async fn failed_recent_open_keeps_live_database() {
        assert_failed_saved_open_keeps_live_database("recent").await;
    }

    #[tokio::test]
    async fn failed_resume_keeps_live_database() {
        assert_failed_saved_open_keeps_live_database("resume").await;
    }

    #[test]
    fn failed_first_open_db_keeps_empty_live_database() {
        let fixture = tempfile::tempdir().unwrap();
        let path = fixture.path().join("candidate.locust.db");
        let candidate = Database::open(&path).unwrap();
        candidate
            .save_entries(&[StringEntry::new("hero", "Candidate", "extract.tsv".into())])
            .unwrap();
        candidate
            .set_project_metadata("extraction_warnings", &serde_json::json!(42))
            .unwrap();
        drop(candidate);
        let live = Database::open_in_memory().unwrap();
        let error = open_project_db(
            &live,
            &registry(),
            &path,
            &fixture.path().join("moved"),
            "tsv-test",
        )
        .unwrap_err();
        assert!(error.to_string().contains("expected a sequence"), "{error}");
        assert_eq!(live.get_stats().unwrap().total, 0);
        assert_eq!(live.path(), Path::new(":memory:"));
    }

    #[tokio::test]
    async fn failed_folder_merge_keeps_live_database() {
        // Exercise both complete and partial extraction merge paths.
        for partial in [false, true] {
            let fixture = tempfile::tempdir().unwrap();
            let game = fixture.path().join("candidate");
            std::fs::create_dir(&game).unwrap();
            std::fs::write(game.join("extract.tsv"), "hero\tCandidate\nnew\tNew").unwrap();
            if partial {
                std::fs::write(game.join("unread-container"), "").unwrap();
            }
            let path_a = fixture.path().join("previous.locust.db");
            let path_b = resolve_project_db_path(&game);
            let live = Database::open(&path_a).unwrap();
            live.save_entries(&[StringEntry::new("hero", "Previous", "extract.tsv".into())])
                .unwrap();
            let candidate = Database::open(&path_b).unwrap();
            candidate
                .save_entries(&[StringEntry::new("hero", "Candidate", "extract.tsv".into())])
                .unwrap();
            let candidate_row = serde_json::to_value(candidate.get_entry("hero").unwrap()).unwrap();
            drop(candidate);
            Connection::open(&path_b)
                .unwrap()
                .execute_batch(
                    "CREATE TRIGGER fail_merge BEFORE INSERT ON strings
                     WHEN NEW.id = 'new'
                     BEGIN SELECT RAISE(ABORT, 'forced merge failure'); END;",
                )
                .unwrap();
            let candidate_bytes = std::fs::read(&path_b).unwrap();

            let error = open_project(&live, &registry(), &game, None).unwrap_err();
            assert!(
                error.to_string().contains("forced merge failure"),
                "{error}"
            );
            live.save_translation("hero", "Edited after failure", "manual")
                .await
                .unwrap();
            let previous = Database::read_project_snapshot(&path_a).unwrap();
            assert_eq!(
                previous
                    .get_entry("hero")
                    .unwrap()
                    .unwrap()
                    .translation
                    .as_deref(),
                Some("Edited after failure")
            );
            assert_eq!(live.path(), path_a);
            let candidate = Database::read_project_snapshot(&path_b).unwrap();
            assert_eq!(
                serde_json::to_value(candidate.get_entry("hero").unwrap()).unwrap(),
                candidate_row
            );
            assert_eq!(candidate.get_stats().unwrap().total, 1);
            assert_eq!(std::fs::read(&path_b).unwrap(), candidate_bytes);
        }
    }

    #[test]
    fn opening_busy_game_keeps_live_database_and_source_untouched() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("extract.tsv"), "new\tNew").unwrap();
        let live = Database::open_in_memory().unwrap();
        live.save_entries(&[StringEntry::new("old", "Old", game.join("extract.tsv"))])
            .unwrap();
        let guard = crate::patch::GameLock::acquire(&game).unwrap();
        assert!(open_project(&live, &registry(), &game, None)
            .unwrap_err()
            .to_string()
            .contains("game busy"));
        assert_eq!(live.path(), PathBuf::from(":memory:"));
        assert!(live.get_entry("old").unwrap().is_some());
        assert!(live.get_entry("new").unwrap().is_none());
        assert!(lock_game_source(&game.join("extract.tsv")).is_err());
        drop(guard);
        assert_eq!(
            open_project(&live, &registry(), &game, None)
                .unwrap()
                .total_strings,
            1
        );
    }

    #[tokio::test]
    async fn partial_extraction_preserves_missing_translations_and_persists_warning() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("extract.tsv"), "hero\tHello\nnpc\tWelcome").unwrap();
        let db = Database::open_in_memory().unwrap();
        let reg = registry();
        let first = open_project(&db, &reg, &game, None).unwrap();
        db.save_translation("npc", "Bienvenido", "mock")
            .await
            .unwrap();
        db.update_entry_status("npc", StringStatus::Approved)
            .await
            .unwrap();
        std::fs::write(game.join("extract.tsv"), "hero\tHello").unwrap();
        std::fs::write(game.join("unread-container"), "").unwrap();
        let partial = open_project(&db, &reg, &game, None).unwrap();
        assert_eq!(partial.total_strings, 2);
        assert_eq!(partial.removed, 0);
        assert_eq!(partial.extraction_warnings, ["extra.utoc: encrypted"]);
        let npc = db.get_entry("npc").unwrap().unwrap();
        assert_eq!(npc.translation.as_deref(), Some("Bienvenido"));
        assert_eq!(npc.status, StringStatus::Approved);
        let reopened = open_project_db(&db, &reg, &first.database_path, &game, "tsv-test").unwrap();
        assert_eq!(reopened.extraction_warnings, partial.extraction_warnings);
        std::fs::remove_file(game.join("unread-container")).unwrap();
        let complete = open_project(&db, &reg, &game, None).unwrap();
        assert_eq!(complete.total_strings, 1);
        assert_eq!(complete.removed, 1);
        assert!(complete.extraction_warnings.is_empty());
        assert!(saved_extraction_warnings(&db).unwrap().is_empty());
    }

    fn game_dir(label: &str, tsv: &str) -> tempfile::TempDir {
        let dir_guard = tempfile::Builder::new()
            .prefix(&format!("locust_proj_{label}_"))
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().join("game");
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(dir.join("extract.tsv"), tsv).unwrap();
        dir_guard
    }

    #[test]
    fn sanitize_project_stem_strips_separators_and_reserved_names() {
        assert_eq!(sanitize_project_stem("My/Game"), "My_Game");
        assert_eq!(sanitize_project_stem("CON"), "_CON");
        assert_eq!(sanitize_project_stem("..."), "project");
    }

    #[test]
    fn resolve_project_db_path_prefers_sibling_when_parent_writable() {
        let game_guard = game_dir("sib", "a\tA");
        let game = game_guard.path().join("game");
        let db_path = resolve_project_db_path(&game);
        let parent = game.parent().unwrap();
        let stem = sanitize_project_stem(game.file_name().unwrap().to_str().unwrap());
        assert_eq!(db_path, parent.join(format!("{stem}.locust.db")));
        let _ = std::fs::remove_dir_all(&game);
        let _ = std::fs::remove_file(&db_path);
    }

    #[test]
    fn resolve_project_db_path_falls_back_when_parent_not_writable() {
        let game = Path::new("locked-parent").join("My Game");
        let db_path = resolve_project_db_path_with(&game, &AppConfig::config_dir(), |_| false);
        let name = db_path.file_name().unwrap().to_string_lossy();
        assert!(name.starts_with("My Game-") || name.starts_with("My_Game-"));
        assert!(name.ends_with(".locust.db"));
        assert!(db_path.components().any(|c| c.as_os_str() == "projects"));
    }

    fn saved_folder_fixture() -> (tempfile::TempDir, PathBuf, PathBuf, Vec<PathBuf>) {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        let config = fixture.path().join("config");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("extract.tsv"), "hero\tHello\nnew\tNew").unwrap();
        let candidates = saved_project_db_candidates(&game, &config);
        (fixture, game, config, candidates)
    }

    fn save_folder_translation(database_path: &Path, game: &Path) {
        let saved = Database::open(database_path).unwrap();
        let mut hero = StringEntry::new("hero", "Hello", game.join("extract.tsv"));
        hero.translation = Some("Hola".into());
        hero.status = StringStatus::Approved;
        saved.save_entries(&[hero]).unwrap();
    }

    fn update(
        live: &Database,
        config: &Path,
        database_path: &Path,
        old_game: &Path,
        new_game: &Path,
    ) -> Result<ProjectOpenOutcome> {
        let update = GameUpdate {
            database_path,
            old_game,
            new_game,
            format_id: "tsv-test",
        };
        update_project_with(live, &registry(), &update, config, |_| true)
    }

    #[test]
    fn a_new_version_in_another_folder_gets_the_translation_and_its_own_project() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let old = w10_game(fixture.path(), "Game 1", "hero\tHello");
        let new = w10_game(fixture.path(), "Game 2", "hero\tHello\nvillain\tEvil");
        let project = fixture.path().join("Game 1.locust.db");
        save_folder_translation(&project, &old);

        let live = Database::open_in_memory().unwrap();
        let outcome = update(&live, &config, &project, &old, &new).unwrap();
        assert_eq!(
            outcome.database_path,
            fixture.path().join("Game 2.locust.db")
        );
        assert_eq!(outcome.project_name, "Game 2");
        assert_eq!((outcome.added, outcome.total_strings), (1, 2));
        assert_eq!(live.path(), outcome.database_path);
        let hero = live.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.translation.as_deref(), Some("Hola"));
        assert_eq!(hero.status, StringStatus::Approved);
        assert_eq!(hero.file_path, new.join("extract.tsv"));

        // The project of the old version is as it was.
        let saved = Database::open(&project).unwrap();
        assert_eq!(saved.get_stats().unwrap().total, 1);
        assert_eq!(
            saved.get_entry("hero").unwrap().unwrap().file_path,
            old.join("extract.tsv")
        );
    }

    #[test]
    fn a_new_version_in_the_same_folder_updates_the_project_that_was_chosen() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let game = w10_game(fixture.path(), "Game", "hero\tHello\nvillain\tEvil");
        let project = fixture.path().join("my work.locust.db");
        save_folder_translation(&project, &game);

        let live = Database::open_in_memory().unwrap();
        let outcome = update(&live, &config, &project, &game, &game).unwrap();
        assert_eq!(outcome.database_path, project);
        assert_eq!((outcome.added, outcome.total_strings), (1, 2));
        assert!(!fixture.path().join("Game.locust.db").exists());
    }

    #[test]
    fn a_pivot_project_says_which_new_lines_it_lacks() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let game = w10_game(fixture.path(), "Game", "hero\tHello");
        let first = fixture.path().join("first.locust.db");
        save_folder_translation(&first, &game);
        let pivot = fixture.path().join("pivot.locust.db");
        Database::open(&first).unwrap().pivot_to(&pivot).unwrap();

        let live = Database::open_in_memory().unwrap();
        let same = update(&live, &config, &pivot, &game, &game).unwrap();
        assert!(same.extraction_warnings.is_empty());

        std::fs::write(
            game.join("extract.tsv"),
            "hero\tHello\nvillain\tEvil\nend\tBye",
        )
        .unwrap();
        let outcome = update(&live, &config, &pivot, &game, &game).unwrap();
        assert_eq!((outcome.added, outcome.total_strings), (0, 1));
        let [warning] = &outcome.extraction_warnings[..] else {
            panic!("{:?}", outcome.extraction_warnings);
        };
        assert!(
            warning.starts_with("2 text(s) of the game are not in this pivot project"),
            "{warning}"
        );
        assert!(saved_extraction_warnings(&live).unwrap() == [warning.as_str()]);
        // A project of the game itself takes them.
        let own = update(&live, &config, &first, &game, &game).unwrap();
        assert_eq!(own.added, 2);
        assert!(own.extraction_warnings.is_empty());
    }

    #[test]
    fn a_new_version_with_its_own_project_is_not_replaced() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let old = w10_game(fixture.path(), "Game 1", "hero\tHello");
        let new = w10_game(fixture.path(), "Game 2", "hero\tHello");
        let project = fixture.path().join("Game 1.locust.db");
        let other = fixture.path().join("Game 2.locust.db");
        save_folder_translation(&project, &old);
        save_folder_translation(&other, &new);
        let before = std::fs::read(&other).unwrap();

        let live = Database::open_in_memory().unwrap();
        let error = update(&live, &config, &project, &old, &new).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("the new version already has a Locust project"),
            "{error}"
        );
        assert_eq!(std::fs::read(&other).unwrap(), before);
        assert_eq!(live.path(), PathBuf::from(":memory:"));
    }

    #[test]
    fn an_update_never_joins_the_rest_of_another_project() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let old = w10_game(fixture.path(), "Game 1", "hero\tHello");
        let new = w10_game(fixture.path(), "Game 2", "hero\tHello");
        let project = fixture.path().join("Game 1.locust.db");
        save_folder_translation(&project, &old);
        // SQLite would read it into any project with this name.
        let rest = fixture.path().join("Game 2.locust.db-wal");
        std::fs::write(&rest, b"saved work").unwrap();

        let live = Database::open_in_memory().unwrap();
        let error = update(&live, &config, &project, &old, &new).unwrap_err();
        let error = error.to_string();
        assert!(error.contains(&rest.display().to_string()), "{error}");
        assert_eq!(std::fs::read(&rest).unwrap(), b"saved work");
        assert!(!fixture.path().join("Game 2.locust.db").exists());
    }

    #[test]
    fn another_game_does_not_take_the_place_of_a_new_version() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let old = w10_game(fixture.path(), "Game", "hero\tHello");
        let other = w10_game(fixture.path(), "Other", "hero\tGood evening");
        let project = fixture.path().join("Game.locust.db");
        save_folder_translation(&project, &old);

        let live = Database::open_in_memory().unwrap();
        let error = update(&live, &config, &project, &old, &other).unwrap_err();
        assert!(
            error
                .to_string()
                .contains("not a version of the same game: 0 of the 1 translated"),
            "{error}"
        );
        let mut left: Vec<_> = std::fs::read_dir(fixture.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name.contains("Other"))
            .collect();
        left.sort();
        assert_eq!(left, ["Other"], "no half-made project stays behind");
        assert_eq!(live.path(), PathBuf::from(":memory:"));
    }

    #[test]
    fn rows_that_an_incomplete_reading_keeps_follow_the_new_version() {
        let fixture = tempfile::tempdir().unwrap();
        let config = fixture.path().join("config");
        let old = w10_game(fixture.path(), "Game 1", "hero\tHello");
        let new = w10_game(fixture.path(), "Game 2", "hero\tHello");
        std::fs::write(new.join("unread-container"), "").unwrap();
        let project = fixture.path().join("Game 1.locust.db");
        save_folder_translation(&project, &old);
        // The old version was deleted.
        std::fs::remove_dir_all(&old).unwrap();
        let mut extra = StringEntry::new("locked", "Bye", old.join("extract.tsv"));
        extra.translation = Some("Chau".into());
        Database::open(&project)
            .unwrap()
            .save_entries(&[extra])
            .unwrap();

        let live = Database::open_in_memory().unwrap();
        let outcome = update(&live, &config, &project, &old, &new).unwrap();
        assert!(!outcome.extraction_warnings.is_empty());
        let kept = live.get_entry("locked").unwrap().unwrap();
        assert_eq!(kept.translation.as_deref(), Some("Chau"));
        assert!(kept.file_path.ends_with(Path::new("Game 2/extract.tsv")));
    }

    #[test]
    fn folder_db_selection_reuses_fallback_when_parent_is_writable() {
        let (_fixture, game, config, candidates) = saved_folder_fixture();
        save_folder_translation(&candidates[1], &game);
        assert!(dir_is_writable(game.parent().unwrap()));
        assert_eq!(
            folder_open_db_path_with(&game, &config, |_| true).unwrap(),
            candidates[1]
        );
        assert!(!candidates[0].exists());
    }

    #[test]
    fn folder_db_selection_reuses_adjacent_when_parent_is_unwritable() {
        let (_fixture, game, config, candidates) = saved_folder_fixture();
        save_folder_translation(&candidates[0], &game);
        assert_eq!(
            folder_open_db_path_with(&game, &config, |_| false).unwrap(),
            candidates[0]
        );
        assert!(!candidates[1].exists());
    }

    #[test]
    fn folder_db_selection_rejects_distinct_saved_dbs() {
        let (_fixture, game, config, candidates) = saved_folder_fixture();
        for path in &candidates {
            save_folder_translation(path, &game);
        }
        assert!(!same_saved_db(&candidates[0], &candidates[1]));
        let before: Vec<_> = candidates.iter().map(|p| snapshot_db_sidecars(p)).collect();
        let error = folder_open_db_path_with(&game, &config, |_| true).unwrap_err();
        assert_eq!(
            error.to_string(),
            ambiguous_saved_dbs_error(&candidates).to_string()
        );
        for (path, snapshot) in candidates.iter().zip(before) {
            assert_eq!(snapshot_db_sidecars(path), snapshot);
        }
    }

    #[test]
    fn folder_db_selection_without_saved_db_keeps_writability_choice() {
        let (_fixture, game, config, candidates) = saved_folder_fixture();
        for writable in [true, false] {
            assert_eq!(
                folder_open_db_path_with(&game, &config, |_| writable).unwrap(),
                candidates[usize::from(!writable)]
            );
        }
        assert!(candidates.iter().all(|p| !p.exists()));
    }

    fn assert_folder_open_reuses_saved_db(parent_writable: bool) {
        let (_fixture, game, config, candidates) = saved_folder_fixture();
        let saved_index = usize::from(parent_writable);
        let saved_path = &candidates[saved_index];
        save_folder_translation(saved_path, &game);
        let live = Database::open_in_memory().unwrap();
        let outcome = open_project_with(&live, &registry(), &game, None, &config, |_| {
            parent_writable
        })
        .unwrap();
        assert_eq!(&outcome.database_path, saved_path);
        assert_eq!(&live.path(), saved_path);
        assert_eq!(outcome.added, 1, "folder open must merge new source rows");
        assert_eq!(outcome.preserved_translations, 1);
        assert_eq!(outcome.total_strings, 2);
        let hero = live.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.translation.as_deref(), Some("Hola"));
        assert_eq!(hero.status, StringStatus::Approved);
        assert_eq!(live.get_entry("new").unwrap().unwrap().source, "New");
        assert!(!candidates[1 - saved_index].exists());
        drop(live);
        let saved = Database::read_project_snapshot(saved_path).unwrap();
        assert_eq!(saved.get_stats().unwrap().total, 2);
        assert_eq!(
            saved
                .get_entry("hero")
                .unwrap()
                .unwrap()
                .translation
                .as_deref(),
            Some("Hola")
        );
    }

    #[test]
    fn folder_open_merges_fallback_when_parent_is_writable() {
        assert_folder_open_reuses_saved_db(true);
    }

    #[test]
    fn folder_open_merges_adjacent_when_parent_is_unwritable() {
        assert_folder_open_reuses_saved_db(false);
    }

    #[test]
    fn folder_open_ambiguous_dbs_keeps_files_and_live_database_unchanged() {
        let (fixture, game, config, candidates) = saved_folder_fixture();
        for path in &candidates {
            save_folder_translation(path, &game);
        }
        let before: Vec<_> = candidates.iter().map(|p| snapshot_db_sidecars(p)).collect();
        let live_path = fixture.path().join("previous.locust.db");
        let live = Database::open(&live_path).unwrap();
        let keep = StringEntry::new("keep", "Previous", "previous.tsv".into());
        live.save_entries(&[keep]).unwrap();
        let row_before = serde_json::to_value(live.get_entry("keep").unwrap()).unwrap();
        // Snapshot between SQL reads, which can update SQLite WAL read marks.
        let live_before = snapshot_db_sidecars(&live_path);
        let error = open_project_with(
            &live,
            &panic_extract_registry(),
            &game,
            Some("tsv-no-extract"),
            &config,
            |_| true,
        )
        .unwrap_err();
        assert_eq!(
            error.to_string(),
            ambiguous_saved_dbs_error(&candidates).to_string()
        );
        assert!(
            snapshot_db_sidecars(&live_path) == live_before,
            "ambiguous folder open must not change the live database or its sidecars"
        );
        assert_eq!(live.path(), live_path);
        assert_eq!(
            serde_json::to_value(live.get_entry("keep").unwrap()).unwrap(),
            row_before
        );
        assert_eq!(live.get_stats().unwrap().total, 1);
        for (path, snapshot) in candidates.iter().zip(before) {
            assert_eq!(snapshot_db_sidecars(path), snapshot);
        }
    }

    #[test]
    fn folder_open_without_saved_db_keeps_writability_choice() {
        for writable in [true, false] {
            let (_fixture, game, config, candidates) = saved_folder_fixture();
            let live = Database::open_in_memory().unwrap();
            let outcome =
                open_project_with(&live, &registry(), &game, None, &config, |_| writable).unwrap();
            assert_eq!(outcome.database_path, candidates[usize::from(!writable)]);
            assert_eq!(live.path(), outcome.database_path);
            assert_eq!(outcome.added, 2);
            assert_eq!(outcome.total_strings, 2);
            assert!(!candidates[usize::from(writable)].exists());
        }
    }

    #[tokio::test]
    async fn test_open_same_game_preserves_translations() {
        let game_guard = game_dir("same", "hero\tHello\nnpc\tWelcome");
        let game = game_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let reg = registry();

        let first = open_project(&db, &reg, &game, None).unwrap();
        assert!(first.added >= 2);
        assert_eq!(first.preserved_translations, 0);

        assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
        db.update_entry_status("hero", StringStatus::Approved)
            .await
            .unwrap();

        let second = open_project(&db, &reg, &game, None).unwrap();
        assert!(second.preserved_translations > 0);
        assert_eq!(second.added, 0);
        let hero = db.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.translation.as_deref(), Some("Hola"));
        assert_eq!(hero.status, StringStatus::Approved);

        let db_path = db.path();
        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[tokio::test]
    async fn test_open_game_b_does_not_destroy_game_a() {
        let game_a_guard = game_dir("A", "hero\tHello");
        let game_a = game_a_guard.path().join("game");
        let game_b_guard = game_dir("B", "villain\tEvil");
        let game_b = game_b_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let reg = registry();

        open_project(&db, &reg, &game_a, None).unwrap();
        assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
        let db_a = db.path();

        open_project(&db, &reg, &game_b, None).unwrap();
        assert!(db.get_entry("hero").unwrap().is_none());
        assert!(db.get_entry("villain").unwrap().is_some());

        open_project(&db, &reg, &game_a, None).unwrap();
        let hero = db.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.translation.as_deref(), Some("Hola"));
        assert!(db.get_entry("villain").unwrap().is_none());

        let live_path = db.path();
        drop(db);
        let _ = std::fs::remove_file(&live_path);
        let _ = std::fs::remove_file(&db_a);
        let _ = std::fs::remove_dir_all(&game_a);
        let _ = std::fs::remove_dir_all(&game_b);
    }

    #[tokio::test]
    async fn test_open_stale_source_resets_status() {
        let game_guard = game_dir("stale", "npc\tWelcome");
        let game = game_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let reg = registry();
        open_project(&db, &reg, &game, None).unwrap();
        assert!(db
            .save_translation("npc", "Bienvenido", "mock")
            .await
            .unwrap());
        db.update_entry_status("npc", StringStatus::Approved)
            .await
            .unwrap();

        std::fs::write(game.join("extract.tsv"), "npc\tWelcome, traveler").unwrap();
        let out = open_project(&db, &reg, &game, None).unwrap();
        assert_eq!(out.stale_source_reset, 1);
        let npc = db.get_entry("npc").unwrap().unwrap();
        assert_eq!(npc.source, "Welcome, traveler");
        assert_eq!(npc.translation.as_deref(), Some("Bienvenido"));
        assert_eq!(npc.status, StringStatus::Pending);

        let db_path = db.path();
        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[tokio::test]
    async fn test_open_removes_entries_gone_from_game() {
        let game_guard = game_dir("gone", "keep\tStay\ndrop\tLeave");
        let game = game_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let reg = registry();
        open_project(&db, &reg, &game, None).unwrap();
        assert!(db.get_entry("drop").unwrap().is_some());

        std::fs::write(game.join("extract.tsv"), "keep\tStay").unwrap();
        let out = open_project(&db, &reg, &game, None).unwrap();
        assert_eq!(out.removed, 1);
        assert!(db.get_entry("drop").unwrap().is_none());
        assert!(db.get_entry("keep").unwrap().is_some());

        let db_path = db.path();
        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn test_http_and_tauri_share_open_project() {
        // Both HTTP POST /api/project/open and the Tauri command call
        // `open_project` below. Same inputs → same merge result.
        let game_guard = game_dir("share", "a\tA");
        let game = game_guard.path().join("game");
        let db_http = Database::open_in_memory().unwrap();
        let db_tauri = Database::open_in_memory().unwrap();
        let reg = registry();

        let http = open_project(&db_http, &reg, &game, None).unwrap();
        // Re-open onto a second live Database as the other UI path would.
        // Windows will not unlink a SQLite file while this handle is open.
        drop(db_http);
        let _ = std::fs::remove_file(&http.database_path);
        let tauri = open_project(&db_tauri, &reg, &game, None).unwrap();

        assert_eq!(http.added, tauri.added);
        assert_eq!(http.updated, tauri.updated);
        assert_eq!(http.stale_source_reset, tauri.stale_source_reset);
        assert_eq!(http.removed, tauri.removed);
        assert_eq!(http.preserved_translations, tauri.preserved_translations);
        assert_eq!(http.database_path, tauri.database_path);

        drop(db_tauri);
        let _ = std::fs::remove_file(&tauri.database_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn open_project_is_reachable_as_shared_core_entry() {
        // Compile-time contract: callers import this single function.
        let _: fn(&Database, &FormatRegistry, &Path, Option<&str>) -> Result<ProjectOpenOutcome> =
            open_project;
    }

    struct PanicExtractPlugin;

    impl FormatPlugin for PanicExtractPlugin {
        fn id(&self) -> &str {
            "tsv-no-extract"
        }
        fn name(&self) -> &str {
            "No Extract"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".tsv"]
        }
        fn detect(&self, _path: &Path) -> bool {
            true
        }
        fn extract(&self, _path: &Path) -> Result<Vec<StringEntry>> {
            panic!("open_project_db must not extract");
        }
        fn inject(&self, _path: &Path, _entries: &[StringEntry]) -> Result<InjectionReport> {
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 0,
                strings_written: 0,
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: Vec::new(),
            })
        }
    }

    fn panic_extract_registry() -> FormatRegistry {
        let mut reg = FormatRegistry::new();
        reg.register(Box::new(PanicExtractPlugin));
        reg
    }

    fn write_locust_db(
        label: &str,
        rows: &[(&str, &str, Option<&str>)],
    ) -> (tempfile::TempDir, PathBuf) {
        let path_guard = tempfile::Builder::new()
            .prefix(&format!("locust_opendb_{label}_"))
            .tempdir()
            .unwrap();
        let path = path_guard.path().join("fixture.locust.db");
        let db = Database::open(&path).unwrap();
        let entries: Vec<StringEntry> = rows
            .iter()
            .map(|(id, source, translation)| {
                let mut e = StringEntry::new(*id, *source, PathBuf::from("data/a.json"));
                if let Some(t) = translation {
                    e.translation = Some((*t).to_string());
                    e.status = StringStatus::Translated;
                }
                e
            })
            .collect();
        db.save_entries(&entries).unwrap();
        drop(db);
        (path_guard, path)
    }

    fn snapshot_db_sidecars(path: &Path) -> Vec<(String, Vec<u8>)> {
        let mut out = Vec::new();
        for suffix in ["", "-wal", "-shm"] {
            let p = PathBuf::from(format!("{}{suffix}", path.display()));
            if p.is_file() {
                out.push((suffix.to_string(), std::fs::read(&p).unwrap()));
            }
        }
        out
    }

    #[test]
    fn open_project_db_is_reachable_as_shared_core_entry() {
        let _: fn(&Database, &FormatRegistry, &Path, &Path, &str) -> Result<ProjectOpenOutcome> =
            open_project_db;
    }

    #[test]
    fn open_project_db_opens_pivoted_db_without_extract_or_row_change() {
        use crate::database::EntryFilter;

        let (_source_path_guard, source_path) = write_locust_db(
            "src",
            &[
                ("a", "Hello", Some("Hola")),
                ("b", "World", Some("Mundo")),
                ("c", "Skip", None),
            ],
        );
        let source_db = Database::open(&source_path).unwrap();
        let pivot_path_guard = tempfile::Builder::new()
            .prefix("locust_opendb_pivot_")
            .tempdir()
            .unwrap();
        let pivot_path = pivot_path_guard.path().join("fixture.locust.db");
        let pivoted = source_db.pivot_to(&pivot_path).unwrap();
        assert_eq!(pivoted.entries, 2);
        drop(source_db);
        let source_snapshot = snapshot_db_sidecars(&source_path);

        let snap = Database::open(&pivot_path).unwrap();
        let before = snap.get_entries(&EntryFilter::default()).unwrap();
        drop(snap);

        let live = Database::open_in_memory().unwrap();
        let game_guard = tempfile::Builder::new()
            .prefix("locust_opendb_game_")
            .tempdir()
            .unwrap();
        let game = game_guard.path().join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("extract.tsv"), "hero\tEXTRACTED").unwrap();

        let reg = panic_extract_registry();
        let out = open_project_db(&live, &reg, &pivot_path, &game, "tsv-no-extract").unwrap();

        assert_eq!(out.total_strings, 2);
        assert_eq!(out.added, 0);
        assert_eq!(out.updated, 0);
        assert_eq!(out.stale_source_reset, 0);
        assert_eq!(out.removed, 0);
        assert_eq!(out.preserved_translations, 0);
        assert_eq!(out.format_id, "tsv-no-extract");
        assert_eq!(out.format_name, "No Extract");
        assert_eq!(out.project_path, game);
        assert_eq!(out.database_path, pivot_path);
        assert_eq!(live.path(), pivot_path);

        let after = live.get_entries(&EntryFilter::default()).unwrap();
        assert_eq!(after.len(), before.len());
        for e in &before {
            let got = after.iter().find(|x| x.id == e.id).expect(&e.id);
            assert_eq!(got.source, e.source);
            assert_eq!(got.translation, e.translation);
            assert_eq!(got.status, e.status);
        }
        assert!(after.iter().any(|e| e.source == "Hola"));
        assert!(after.iter().any(|e| e.source == "Mundo"));
        assert!(!after
            .iter()
            .any(|e| e.source == "EXTRACTED" || e.id == "hero"));
        assert!(!after.iter().any(|e| e.id == "c"));

        assert_eq!(snapshot_db_sidecars(&source_path), source_snapshot);

        drop(live);
        let _ = std::fs::remove_file(&source_path);
        let _ = std::fs::remove_file(&pivot_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn open_project_db_rejects_unrelated_db_and_leaves_live_connection() {
        let (_live_path_guard, live_path) =
            write_locust_db("live", &[("keep", "Stay", Some("Queda"))]);
        let live = Database::open(&live_path).unwrap();

        let other_guard = tempfile::Builder::new()
            .prefix("locust_opendb_other_")
            .tempdir()
            .unwrap();
        let other = other_guard.path().join("fixture.db");
        {
            let conn = rusqlite::Connection::open(&other).unwrap();
            conn.execute("CREATE TABLE foo (id INTEGER PRIMARY KEY)", [])
                .unwrap();
            conn.execute("INSERT INTO foo (id) VALUES (1)", []).unwrap();
        }
        let other_bytes = std::fs::read(&other).unwrap();

        let game_guard = tempfile::Builder::new()
            .prefix("locust_opendb_g_")
            .tempdir()
            .unwrap();
        let game = game_guard.path().join("game");
        std::fs::create_dir(&game).unwrap();

        let err = open_project_db(&live, &registry(), &other, &game, "tsv-test").unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("not a locust project database"),
            "clean error: {err}"
        );

        assert_eq!(live.path(), live_path);
        let keep = live.get_entry("keep").unwrap().unwrap();
        assert_eq!(keep.source, "Stay");
        assert_eq!(keep.translation.as_deref(), Some("Queda"));
        assert_eq!(std::fs::read(&other).unwrap(), other_bytes);

        drop(live);
        let _ = std::fs::remove_file(&live_path);
        let _ = std::fs::remove_file(&other);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn open_project_db_rejects_missing_file() {
        let live = Database::open_in_memory().unwrap();
        let missing = std::env::temp_dir().join(format!(
            "locust_opendb_missing_{}.locust.db",
            uuid::Uuid::new_v4()
        ));
        let err = open_project_db(&live, &registry(), &missing, Path::new("game"), "tsv-test")
            .unwrap_err();
        match err {
            LocustError::ProjectNotFound(p) => {
                assert!(p.contains("locust_opendb_missing_"), "{p}");
            }
            other => panic!("expected ProjectNotFound, got {other}"),
        }
        assert_eq!(live.path(), PathBuf::from(":memory:"));
    }

    #[test]
    fn open_project_db_rejects_directory() {
        let live = Database::open_in_memory().unwrap();
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_opendb_dir_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let err = open_project_db(&live, &registry(), &dir, &dir, "tsv-test").unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("not a locust project database"),
            "clean error: {err}"
        );
        assert_eq!(live.path(), PathBuf::from(":memory:"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn open_project_db_rejects_unknown_format() {
        let (_db_path_guard, db_path) = write_locust_db("fmt", &[("a", "A", None)]);
        let live = Database::open_in_memory().unwrap();
        let err = open_project_db(
            &live,
            &registry(),
            &db_path,
            Path::new("game"),
            "not-a-format",
        )
        .unwrap_err();
        match err {
            LocustError::UnsupportedFormat(msg) => {
                assert!(msg.contains("not-a-format"), "{msg}");
            }
            other => panic!("expected UnsupportedFormat, got {other}"),
        }
        assert_eq!(live.path(), PathBuf::from(":memory:"));
        drop(live);
        let _ = std::fs::remove_file(&db_path);
    }

    fn copy_translated_db(src: &Path, dest: &Path) {
        if let Some(parent) = dest.parent() {
            std::fs::create_dir_all(parent).unwrap();
        }
        std::fs::copy(src, dest).unwrap();
    }

    #[test]
    fn open_recent_project_is_reachable_as_shared_core_entry() {
        let _: fn(&Database, &FormatRegistry, &Path, Option<&str>) -> Result<ProjectOpenOutcome> =
            open_recent_project;
    }

    #[tokio::test]
    async fn open_recent_preserves_translations_when_game_bytes_change() {
        let game_guard = game_dir("legacy_saved", "hero\tHello\nnpc\tWelcome");
        let game = game_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let reg = registry();
        let first = open_project(&db, &reg, &game, None).unwrap();
        assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
        db.update_entry_status("hero", StringStatus::Approved)
            .await
            .unwrap();

        std::fs::write(
            game.join("extract.tsv"),
            "hero\tHello, traveler\nnpc\tWelcome",
        )
        .unwrap();
        let saved = open_recent_project(&db, &reg, &game, None).unwrap();
        assert_eq!(saved.stale_source_reset, 0);
        assert_eq!(saved.added, 0);
        assert_eq!(saved.updated, 0);
        assert_eq!(saved.removed, 0);
        assert_eq!(saved.database_path, first.database_path);
        let hero = db.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.source, "Hello");
        assert_eq!(hero.translation.as_deref(), Some("Hola"));
        assert_eq!(hero.status, StringStatus::Approved);

        let explicit = open_project(&db, &reg, &game, None).unwrap();
        assert_eq!(explicit.stale_source_reset, 1);
        let hero = db.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.source, "Hello, traveler");
        assert_eq!(hero.translation.as_deref(), Some("Hola"));
        assert_eq!(hero.status, StringStatus::Pending);

        let db_path = db.path();
        drop(db);
        let _ = std::fs::remove_file(&db_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn open_recent_missing_saved_db_extracts() {
        let game_guard = game_dir("legacy_missing", "hero\tHello");
        let game = game_guard.path().join("game");
        let live = Database::open_in_memory().unwrap();
        let data = tempfile::tempdir().unwrap();
        let out = open_recent_project_with(&live, &registry(), &game, None, data.path()).unwrap();
        assert!(out.added >= 1);
        assert_eq!(live.get_entry("hero").unwrap().unwrap().source, "Hello");
        drop(live);
        let _ = std::fs::remove_file(&out.database_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn open_recent_invalid_saved_db_does_not_extract() {
        let game_guard = game_dir("legacy_invalid", "hero\tEXTRACTED");
        let game = game_guard.path().join("game");
        let adjacent = saved_project_db_candidates(&game, Path::new("/unused"))[0].clone();
        std::fs::write(&adjacent, b"not-a-sqlite-database").unwrap();
        let live = Database::open_in_memory().unwrap();
        let err = open_recent_project_with(
            &live,
            &panic_extract_registry(),
            &game,
            Some("tsv-no-extract"),
            Path::new("/unused"),
        )
        .unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("not a locust project database"),
            "invalid saved DB must surface: {err}"
        );
        assert_eq!(live.path(), PathBuf::from(":memory:"));
        assert!(live.get_entry("hero").unwrap().is_none());
        drop(live);
        let _ = std::fs::remove_file(&adjacent);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn open_recent_metadata_error_does_not_extract() {
        let game_guard = game_dir("legacy_meta_err", "hero\tEXTRACTED");
        let game = game_guard.path().join("game");
        let data = tempfile::tempdir().unwrap();
        let candidates = saved_project_db_candidates(&game, data.path());
        let adjacent = candidates[0].clone();
        std::fs::write(&adjacent, b"existing-unreadable-candidate").unwrap();

        let live = Database::open_in_memory().unwrap();
        live.save_entries(&[StringEntry::new("keep", "Stay", game.join("extract.tsv"))])
            .unwrap();
        let live_bytes = std::fs::read(&adjacent).unwrap();

        let err = open_recent_project_with_metadata(
            &live,
            &panic_extract_registry(),
            &game,
            Some("tsv-no-extract"),
            data.path(),
            |path| {
                Err(std::io::Error::new(
                    std::io::ErrorKind::PermissionDenied,
                    format!("candidate metadata denied: {}", path.display()),
                ))
            },
        )
        .unwrap_err();
        let msg = err.to_string().to_lowercase();
        assert!(
            msg.contains("cannot read project database candidate") && msg.contains("denied"),
            "metadata failure must surface, not extract: {err}"
        );
        assert_eq!(live.path(), PathBuf::from(":memory:"));
        assert_eq!(live.get_entry("keep").unwrap().unwrap().source, "Stay");
        assert!(live.get_entry("hero").unwrap().is_none());
        assert_eq!(std::fs::read(&adjacent).unwrap(), live_bytes);

        drop(live);
        let _ = std::fs::remove_file(&adjacent);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn unique_existing_saved_dbs_skips_missing_and_non_files() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no.locust.db");
        let folder = dir.path().join("dir.locust.db");
        std::fs::create_dir(&folder).unwrap();
        let found = unique_existing_saved_dbs(&[missing, folder]).unwrap();
        assert!(found.is_empty());
    }

    #[tokio::test]
    async fn open_recent_uses_profile_fallback_without_writability_probe() {
        let game_guard = game_dir("legacy_fallback", "hero\tHello");
        let game = game_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let first = open_project(&db, &registry(), &game, None).unwrap();
        assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
        let original = first.database_path.clone();
        drop(db);

        let data = tempfile::tempdir().unwrap();
        let candidates = saved_project_db_candidates(&game, data.path());
        let fallback = candidates[1].clone();
        copy_translated_db(&original, &fallback);
        std::fs::remove_file(&original).unwrap();

        std::fs::write(game.join("extract.tsv"), "hero\tChanged").unwrap();
        let live = Database::open_in_memory().unwrap();
        let out = open_recent_project_with(&live, &registry(), &game, None, data.path()).unwrap();
        assert_eq!(out.database_path, fallback);
        assert_eq!(out.stale_source_reset, 0);
        let hero = live.get_entry("hero").unwrap().unwrap();
        assert_eq!(hero.source, "Hello");
        assert_eq!(hero.translation.as_deref(), Some("Hola"));

        drop(live);
        let _ = std::fs::remove_file(&fallback);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn open_recent_rejects_ambiguous_distinct_saved_dbs() {
        let game_guard = game_dir("legacy_ambiguous", "hero\tHello");
        let game = game_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let first = open_project(&db, &registry(), &game, None).unwrap();
        let original = first.database_path.clone();
        drop(db);

        let data = tempfile::tempdir().unwrap();
        let candidates = saved_project_db_candidates(&game, data.path());
        copy_translated_db(&original, &candidates[1]);
        assert!(candidates[0].is_file(), "adjacent from first open");
        assert!(candidates[1].is_file());
        assert!(!same_saved_db(&candidates[0], &candidates[1]));

        let live = Database::open_in_memory().unwrap();
        let err =
            open_recent_project_with(&live, &registry(), &game, None, data.path()).unwrap_err();
        let msg = err.to_string();
        let lower = msg.to_lowercase();
        assert!(lower.contains("open a .locust.db explicitly"), "{msg}");
        assert!(msg.contains(&candidates[0].display().to_string()), "{msg}");
        assert!(msg.contains(&candidates[1].display().to_string()), "{msg}");
        assert_eq!(live.path(), PathBuf::from(":memory:"));

        drop(live);
        let _ = std::fs::remove_file(&candidates[0]);
        let _ = std::fs::remove_file(&candidates[1]);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[tokio::test]
    async fn open_recent_same_file_aliases_are_one_candidate() {
        let game_guard = game_dir("legacy_alias", "hero\tHello");
        let game = game_guard.path().join("game");
        let db = Database::open_in_memory().unwrap();
        let first = open_project(&db, &registry(), &game, None).unwrap();
        assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
        let original = first.database_path.clone();
        drop(db);

        let data = tempfile::tempdir().unwrap();
        let candidates = saved_project_db_candidates(&game, data.path());
        std::fs::create_dir_all(candidates[1].parent().unwrap()).unwrap();
        std::fs::hard_link(&original, &candidates[1]).expect("NTFS hard link");
        assert!(same_saved_db(&candidates[0], &candidates[1]));

        std::fs::write(game.join("extract.tsv"), "hero\tChanged").unwrap();
        let live = Database::open_in_memory().unwrap();
        let out = open_recent_project_with(&live, &registry(), &game, None, data.path()).unwrap();
        assert_eq!(out.stale_source_reset, 0);
        assert_eq!(live.get_entry("hero").unwrap().unwrap().source, "Hello");

        drop(live);
        let _ = std::fs::remove_file(&candidates[0]);
        let _ = std::fs::remove_file(&candidates[1]);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[test]
    fn a_read_only_game_file_is_named_and_only_stops_a_direct_injection_that_changes_it() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        std::fs::create_dir(&game).unwrap();
        let script = game.join("extract.tsv");
        std::fs::write(&script, "hero\tOriginal").unwrap();
        std::fs::write(game.join("other.txt"), "other").unwrap();
        let mut permissions = std::fs::metadata(&script).unwrap().permissions();
        permissions.set_readonly(true);
        std::fs::set_permissions(&script, permissions).unwrap();
        let inject = |name: &'static str| {
            crate::injection_transaction::run(
                &game,
                "tsv-test",
                Some("en"),
                || Ok(()),
                move |_, selected| {
                    let file = selected.join(name);
                    std::fs::write(&file, "translated")?;
                    Ok(InjectionReport {
                        files_modified: 1,
                        strings_written: 1,
                        strings_skipped: 0,
                        warnings: vec![],
                        files_written: vec![file],
                        skip_reasons: Default::default(),
                    })
                },
                |_| Ok(()),
            )
        };
        let error = inject("extract.tsv").unwrap_err().to_string();
        assert!(
            error.contains("read-only game file: extract.tsv (1 in total)"),
            "{error}"
        );
        assert_eq!(std::fs::read(&script).unwrap(), b"hero\tOriginal");
        let (_, report, _) = inject("other.txt").unwrap();
        assert_eq!(report.files_modified, 1);
        assert_eq!(
            std::fs::read(game.join("other.txt")).unwrap(),
            b"translated"
        );
        assert!(std::fs::metadata(&script).unwrap().permissions().readonly());
        crate::injection_transaction::make_writable(&script).unwrap();
        inject("extract.tsv").unwrap();
    }

    #[test]
    fn a_preflight_names_the_restore_that_was_stopped() {
        let fixture = tempfile::tempdir().unwrap();
        let game = fixture.path().join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("extract.tsv"), "hero\tOriginal").unwrap();
        std::fs::write(game.join(".locust-unfinished-restore"), "backup-7").unwrap();
        let found = preflight_project_open_with(&registry(), &game, None, fixture.path()).unwrap();
        let ProjectOpenPreflight::NeedsAttention { reason } = found else {
            panic!("a half-restored game needs attention");
        };
        assert!(reason.contains("backup-7"), "{reason}");
    }

    #[test]
    fn direct_project_resume_deduplicates_aliases_but_rejects_distinct_candidates() {
        for case in ["alias", "distinct", "fallback"] {
            let fixture = tempfile::tempdir().unwrap();
            let game = fixture.path().join("game");
            std::fs::create_dir(&game).unwrap();
            std::fs::write(game.join("extract.tsv"), "hero\tOriginal").unwrap();
            let reg = registry();
            let db = Database::open_in_memory().unwrap();
            let opened = open_project(&db, &reg, &game, None).unwrap();
            crate::injection_transaction::run(
                &game,
                "tsv-test",
                Some("en"),
                || Ok(()),
                |_, selected| {
                    let file = selected.join("extract.tsv");
                    std::fs::write(&file, "hero\tTranslated")?;
                    Ok(InjectionReport {
                        files_modified: 1,
                        strings_written: 1,
                        strings_skipped: 0,
                        warnings: vec![],
                        files_written: vec![file],
                        skip_reasons: Default::default(),
                    })
                },
                |report| db.record_injection(Some("en"), &game, &report.files_written),
            )
            .unwrap();
            drop(db);
            let config = fixture.path().join("profile");
            let fallback = saved_project_db_candidates(&game, &config)[1].clone();
            std::fs::create_dir_all(fallback.parent().unwrap()).unwrap();
            match case {
                "alias" => std::fs::hard_link(&opened.database_path, &fallback).unwrap(),
                "distinct" => {
                    std::fs::copy(&opened.database_path, &fallback).unwrap();
                }
                _ => std::fs::rename(&opened.database_path, &fallback).unwrap(),
            }
            let preflight = preflight_project_open_with(&reg, &game, None, &config).unwrap();
            match preflight {
                ProjectOpenPreflight::ResumeAvailable { database_path, .. }
                    if case != "distinct" =>
                {
                    assert_eq!(
                        database_path,
                        if case == "fallback" {
                            fallback
                        } else {
                            opened.database_path
                        }
                    );
                }
                ProjectOpenPreflight::NeedsAttention { reason } if case == "distinct" => {
                    assert!(reason.contains("multiple distinct project databases"));
                }
                other => panic!("{case}: {other:?}"),
            }
        }
    }

    struct FilePlugin;

    impl FormatPlugin for FilePlugin {
        fn id(&self) -> &str {
            "file-test"
        }
        fn name(&self) -> &str {
            "File Test"
        }
        fn supported_extensions(&self) -> &[&str] {
            &[".txt"]
        }
        fn detect(&self, path: &Path) -> bool {
            path.is_file() && path.extension().is_some_and(|e| e == "txt")
        }
        fn extract(&self, path: &Path) -> Result<Vec<StringEntry>> {
            let text = std::fs::read_to_string(path)?;
            Ok(text
                .lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    let (id, source) = line.split_once('\t').unwrap_or((line, line));
                    StringEntry::new(id, source, path.to_path_buf())
                })
                .collect())
        }
        fn inject(&self, _path: &Path, _entries: &[StringEntry]) -> Result<InjectionReport> {
            Ok(InjectionReport {
                skip_reasons: Default::default(),
                files_modified: 0,
                strings_written: 0,
                strings_skipped: 0,
                warnings: Vec::new(),
                files_written: Vec::new(),
            })
        }
    }

    #[tokio::test]
    async fn open_recent_single_file_root_uses_sibling_db() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_proj_file_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let game = dir.join("story.txt");
        std::fs::write(&game, "hero\tHello").unwrap();
        let mut reg = FormatRegistry::new();
        reg.register(Box::new(FilePlugin));
        let db = Database::open_in_memory().unwrap();
        let first = open_project(&db, &reg, &game, None).unwrap();
        assert!(db.save_translation("hero", "Hola", "mock").await.unwrap());
        assert_eq!(
            first.database_path.file_name().unwrap().to_string_lossy(),
            "story.txt.locust.db"
        );

        std::fs::write(&game, "hero\tChanged").unwrap();
        let saved = open_recent_project(&db, &reg, &game, None).unwrap();
        assert_eq!(saved.stale_source_reset, 0);
        assert_eq!(saved.database_path, first.database_path);
        assert_eq!(db.get_entry("hero").unwrap().unwrap().source, "Hello");

        drop(db);
        let _ = std::fs::remove_file(&first.database_path);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
