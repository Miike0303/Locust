use axum::http::StatusCode;
use axum::middleware::{self, Next};
use axum::response::{IntoResponse, Response};
use axum::routing::{delete, get, post};
use axum::Router;
use dashmap::DashMap;
use locust_core::backup::BackupManager;
use locust_core::config::AppConfig;
use locust_core::database::{Database, GlobalMemoryDb};
use locust_core::extraction::FormatRegistry;
use locust_core::glossary::Glossary;
use locust_core::models::OutputMode;
use locust_core::translation::ProviderRegistry;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;
use tokio::sync::{broadcast, RwLock};
use tokio::task::AbortHandle;
use tower_http::cors::{AllowOrigin, Any, CorsLayer};

mod config_persistence;
mod font_patch;
mod injection_recovery;
mod routes;
pub use config_persistence::{public_app_config, remember_open_project, update_app_config};

use routes::backups::{delete_backup, list_backups, restore_backup};
use routes::config_auth::{
    auth_xai_poll, auth_xai_start, get_config, get_format_modes, health, list_formats,
    list_providers, patch_config, provider_health,
};
pub use routes::config_auth::{
    poll_xai_device_login, rebuild_provider_registry, start_xai_device_login, XaiAuthPollRequest,
    XaiAuthPollResponse, XaiAuthStartResponse, XaiAuthStatus,
};
use routes::glossary_memory::{
    add_glossary, clear_memory, delete_glossary, delete_memory_entry, get_glossary, list_memory,
    memory_lang_pairs, memory_stats, memory_suggestions,
};
use routes::inject::{inject, register_lang};
pub use routes::io::{apply_catalog_preview, audit_project_fonts, preview_catalog};
use routes::io::{
    apply_import_preview, export_po, export_source_language, export_tmx, export_xliff, import_po,
    import_tmx, import_xliff, list_validation_issues, preview_import, set_validation_issue_ignored,
    set_validation_kind_ignored, validate, validation_summary,
};
use routes::patch::{
    patch_apply, patch_cancel, patch_identity, patch_pack, patch_recordings, patch_rollback,
    patch_status, patch_verify, patch_ws,
};
use routes::project::{
    pivot_project, project_current, project_open, project_open_db, project_preflight,
    project_resume, project_update,
};
use routes::speakers::{list_speakers, save_speaker_note};
use routes::strings::{
    batch_patch_strings, get_file_stats, get_stats, get_string, get_string_facets,
    get_string_history, get_string_neighbors, get_strings, list_translation_runs, patch_string,
};
pub use routes::text_fit::estimate_text_fit;
use routes::text_fit::text_fit;
pub use routes::translate::{cancel_translation_job, spawn_translation_job};
use routes::translate::{translate_cancel, translate_estimate, translate_start, translate_ws};

type ApiError = (StatusCode, String);

fn err(status: StatusCode, msg: impl ToString) -> ApiError {
    (status, msg.to_string())
}

/// Translation vs patch-apply — same `active_jobs` map, different terminal frames.
#[derive(Clone, Copy)]
enum JobKind {
    Translate,
    Patch,
}

/// Per-job state: abort handle + broadcast sender for progress events.
/// Shared by translation and patch-apply (JSON frames, not a second job system).
pub struct JobState {
    pub abort_handle: AbortHandle,
    pub progress_tx: broadcast::Sender<serde_json::Value>,
    replay: Arc<std::sync::Mutex<Vec<serde_json::Value>>>,
    cancel: tokio_util::sync::CancellationToken,
    kind: JobKind,
    /// Canonical game-folder key for an in-flight patch apply (`None` for translate).
    /// Two applies against the same folder must not race on disk.
    patch_game_key: Option<String>,
}

fn job_event_is_terminal(v: &serde_json::Value) -> bool {
    matches!(
        v.get("type").and_then(|t| t.as_str()),
        Some("completed" | "failed" | "done" | "error")
    )
}

/// Shown verbatim in the desktop "failed to open" toast when a translation
/// is still writing the live database.
pub const TRANSLATION_IN_FLIGHT_MESSAGE: &str = "A translation is still running. Wait for it to finish or cancel it before opening another project.";

/// Shown when a second patch apply targets a folder that already has one running.
pub const PATCH_APPLY_IN_FLIGHT_MESSAGE: &str = "A patch is already being applied to this game folder. Wait for it to finish or cancel it before starting another.";

/// Shown when open/open-db would swap the DB under inject, pivot, or similar.
pub const PROJECT_BUSY_MESSAGE: &str =
    "A project operation is still running. Wait for it to finish before opening another project.";

/// Empty `languages` used to succeed with zero recording — a silent broken patch.
pub const INJECT_EMPTY_LANGUAGES_MESSAGE: &str =
    "inject requires at least one language (e.g. [\"es\"])";

/// Owns the live project until the operation (including detached work) exits.
pub struct ProjectExclusiveGuard(Arc<AtomicUsize>);

impl ProjectExclusiveGuard {
    /// Legacy unconditional reservation. New operations should use
    /// `try_project_operation` to atomically refuse conflicting work.
    pub fn enter(counter: &Arc<AtomicUsize>) -> Self {
        counter.fetch_add(1, Ordering::SeqCst);
        Self(Arc::clone(counter))
    }

    pub fn try_enter(counter: &Arc<AtomicUsize>) -> Result<Self, &'static str> {
        counter
            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
            .map(|_| Self(Arc::clone(counter)))
            .map_err(|_| PROJECT_BUSY_MESSAGE)
    }
}

impl Drop for ProjectExclusiveGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// Stable key for comparing game folders across apply requests.
fn patch_game_key(game_path: &str) -> String {
    let p = Path::new(game_path);
    std::fs::canonicalize(p)
        .or_else(|_| std::path::absolute(p))
        .unwrap_or_else(|_| p.to_path_buf())
        .to_string_lossy()
        .to_string()
}

/// Id of an unfinished patch-apply job targeting the same game folder, if any.
pub fn active_patch_job_for_game(state: &AppState, game_path: &str) -> Option<String> {
    let key = patch_game_key(game_path);
    for job in state.active_jobs.iter() {
        if !matches!(job.kind, JobKind::Patch) {
            continue;
        }
        if job.patch_game_key.as_ref() != Some(&key) {
            continue;
        }
        let finished = job
            .replay
            .lock()
            .map(|log| log.iter().any(job_event_is_terminal))
            .unwrap_or(false);
        if !finished {
            return Some(job.key().clone());
        }
    }
    None
}

/// Id of an in-flight translation job, if any.
///
/// Jobs linger for replay after the worker's event stream ends. This is a UI
/// status query, not admission: cancelled workers may still be draining SQLite
/// writes and retain their project guard. Use `try_project_operation` to enter.
/// Patch-apply jobs never touch `state.db`.
pub fn active_translation_job(state: &AppState) -> Option<String> {
    for job in state.active_jobs.iter() {
        if !matches!(job.kind, JobKind::Translate) {
            continue;
        }
        let finished = job
            .replay
            .lock()
            .map(|log| log.iter().any(job_event_is_terminal))
            .unwrap_or(false);
        if !finished {
            return Some(job.key().clone());
        }
    }
    None
}

/// Unfinished jobs the desktop updater must not cut short by installing and relaunching.
#[derive(Debug, Serialize, PartialEq, Eq)]
pub struct ActiveJobs {
    /// Id of the in-flight translation job, if any.
    pub translation: Option<String>,
    /// Ids of unfinished patch-apply jobs, for any game folder.
    pub patches: Vec<String>,
    /// Whether an operation with no job of its own (injecting, restoring,
    /// opening, importing, rolling a patch back) is running.
    pub project: bool,
}

/// UI status query with the same "unfinished" rule as the per-kind helpers above.
pub fn active_jobs(state: &AppState) -> ActiveJobs {
    let mut patches: Vec<String> = state
        .active_jobs
        .iter()
        .filter(|job| matches!(job.kind, JobKind::Patch))
        .filter(|job| {
            !job.replay
                .lock()
                .map(|log| log.iter().any(job_event_is_terminal))
                .unwrap_or(false)
        })
        .map(|job| job.key().clone())
        .collect();
    patches.sort();
    ActiveJobs {
        translation: active_translation_job(state),
        patches,
        project: state.project_exclusive.load(Ordering::SeqCst) > 0
            || state.rollbacks.load(Ordering::SeqCst) > 0,
    }
}

/// Shared HTTP/Tauri admission. Acquire before awaiting project/provider state,
/// and move the returned guard into any detached task that uses the live DB.
pub fn try_project_operation(state: &AppState) -> Result<ProjectExclusiveGuard, String> {
    if active_translation_job(state).is_some() {
        return Err(TRANSLATION_IN_FLIGHT_MESSAGE.into());
    }
    ProjectExclusiveGuard::try_enter(&state.project_exclusive).map_err(str::to_owned)
}

/// Admission for a request that only reads the live project, possibly with
/// several database calls. It starts only when no operation owns the project,
/// but reserves nothing: a background read must never make a save fail.
pub(crate) struct ProjectRead {
    generation: u64,
}

impl ProjectRead {
    pub(crate) fn begin(state: &AppState) -> Result<Self, ApiError> {
        // Before the check: an open that ends between the two changes it.
        let generation = state.db.generation();
        let refusal = if active_translation_job(state).is_some() {
            TRANSLATION_IN_FLIGHT_MESSAGE
        } else if state.project_exclusive.load(Ordering::SeqCst) != 0 {
            PROJECT_BUSY_MESSAGE
        } else {
            return Ok(Self { generation });
        };
        Err(err(StatusCode::CONFLICT, refusal))
    }

    /// Refuse a result that may mix rows of two projects.
    pub(crate) fn finish<T>(self, state: &AppState, result: T) -> Result<T, ApiError> {
        if state.db.generation() == self.generation {
            Ok(result)
        } else {
            Err(err(
                StatusCode::CONFLICT,
                "project changed while reading; retry",
            ))
        }
    }
}

/// Keep DB ownership through all awaited writes even if the HTTP/Tauri caller
/// drops its response future. SQLite's blocking tasks cannot be cancelled.
pub async fn run_owned_project_operation<T, F>(
    guard: ProjectExclusiveGuard,
    operation: F,
) -> Result<T, tokio::task::JoinError>
where
    T: Send + 'static,
    F: std::future::Future<Output = T> + Send + 'static,
{
    tokio::spawn(async move {
        let _guard = guard;
        operation.await
    })
    .await
}

/// Run synchronous extraction, filesystem or SQLite work on tokio's blocking
/// pool, so it cannot stall the runtime threads that serve other requests (or,
/// in the desktop app, its other async commands). A panic becomes an error.
pub async fn run_blocking<T, F>(work: F) -> Result<T, String>
where
    T: Send + 'static,
    F: FnOnce() -> T + Send + 'static,
{
    tokio::task::spawn_blocking(work)
        .await
        .map_err(|e| format!("background task failed: {e}"))
}

/// Maximum retained frames, including initial/latest state and the terminal.
/// Older informational history yields to these snapshots; see JOB-RETENTION.md.
const JOB_REPLAY_LIMIT: usize = 256;

fn job_event_state_slot(event: &serde_json::Value) -> Option<usize> {
    match event.get("type").and_then(|kind| kind.as_str()) {
        Some("started") => Some(0),
        Some("batch_completed") => Some(1),
        Some("progress") => Some(2),
        Some("string_translated") => Some(3),
        Some("provider_switched") => Some(4),
        Some("validation_failed") => Some(5),
        Some("paused") => Some(6),
        Some("resumed") => Some(7),
        Some("batch_failed") => Some(8),
        _ => None,
    }
}

fn retain_job_event(log: &mut Vec<serde_json::Value>, event: serde_json::Value) {
    let progress = matches!(job_event_state_slot(&event), Some(1 | 2));
    if progress
        && log
            .last()
            .is_some_and(|last| job_event_state_slot(last) == job_event_state_slot(&event))
    {
        *log.last_mut().unwrap() = event;
    } else {
        log.push(event);
    }
    if log.len() > JOB_REPLAY_LIMIT {
        let mut latest = [false; 9];
        let mut pinned = [false; JOB_REPLAY_LIMIT + 1];
        // Keep the initial frame and newest frame (also the sequence watermark).
        pinned[0] = true;
        pinned[log.len() - 1] = true;
        for (index, event) in log.iter().enumerate().rev() {
            if let Some(slot) = job_event_state_slot(event) {
                if !latest[slot] {
                    pinned[index] = true;
                    latest[slot] = true;
                }
            }
        }
        // At most eleven entries are pinned, so a full buffer always has a victim.
        let oldest = pinned.iter().position(|keep| !keep).unwrap();
        log.remove(oldest);
    }
}

fn publish_sequenced_job_event(
    tx: &broadcast::Sender<serde_json::Value>,
    replay: &std::sync::Mutex<Vec<serde_json::Value>>,
    event: serde_json::Value,
) {
    publish_job_event_inner(tx, replay, event, true);
}

// Existing lifecycle fixtures assert raw JSON equality. Keep their entry point
// on the same terminal/retention implementation; production always sequences.
#[cfg(test)]
fn publish_job_event(
    tx: &broadcast::Sender<serde_json::Value>,
    replay: &std::sync::Mutex<Vec<serde_json::Value>>,
    event: serde_json::Value,
) {
    publish_job_event_inner(tx, replay, event, false);
}

fn publish_job_event_inner(
    tx: &broadcast::Sender<serde_json::Value>,
    replay: &std::sync::Mutex<Vec<serde_json::Value>>,
    mut event: serde_json::Value,
    sequence: bool,
) {
    if let Ok(mut log) = replay.lock() {
        // Cancellation and the worker race to publish a terminal event. The
        // first terminal result wins, including for reconnecting WebSockets.
        if log.last().is_some_and(job_event_is_terminal) {
            return;
        }
        if sequence {
            // Allocation, compaction and send share one lock: replay and live
            // have the same total order, even when cancellation wins the race.
            let seq = log
                .last()
                .and_then(|last| last.get("seq"))
                .and_then(|seq| seq.as_u64())
                .unwrap_or(0)
                .checked_add(1)
                .expect("job sequence exhausted");
            event["seq"] = seq.into();
        }
        retain_job_event(&mut log, event.clone());
        let _ = tx.send(event);
    }
}

// ─── State ─────────────────────────────────────────────────────────────────

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ProjectInfo {
    pub path: PathBuf,
    pub format_id: String,
    pub name: String,
    #[serde(default)]
    pub extraction_warnings: Vec<String>,
    #[serde(default)]
    pub database_path: Option<PathBuf>,
    #[serde(default)]
    pub supported_modes: Vec<OutputMode>,
    #[serde(default)]
    pub persistence_warning: Option<String>,
}

/// Saved global memory could not be opened; the temporary fallback is empty.
#[derive(Debug, Serialize)]
pub struct MemoryDegradation {
    pub path: PathBuf,
    pub reason: String,
}

pub struct AppState {
    /// Bounded metric cache shared by HTTP and direct desktop estimates.
    pub text_fit_cache: Arc<std::sync::Mutex<locust_core::text_fit::TextFitCache>>,
    pub format_registry: Arc<FormatRegistry>,
    pub provider_registry: Arc<RwLock<ProviderRegistry>>,
    pub db: Arc<Database>,
    pub glossary: Arc<Glossary>,
    pub config: Arc<RwLock<AppConfig>>,
    /// Captured at state creation; tests never write the user's configuration.
    pub config_path: PathBuf,
    /// A fallback profile may be read, but never persisted over failed input.
    pub config_load_failed: bool,
    pub backup_manager: Arc<BackupManager>,
    pub global_memory: Arc<GlobalMemoryDb>,
    pub global_memory_degraded: Option<MemoryDegradation>,
    pub active_jobs: Arc<DashMap<String, JobState>>,
    /// In-flight xAI device-code grants, keyed by an opaque uuid handle.
    pub xai_pending: Arc<DashMap<String, XaiPendingAuth>>,
    /// Test override for the device-code endpoint. `None` uses production.
    pub xai_device_code_url: Arc<RwLock<Option<String>>>,
    /// Test override for the token endpoint. `None` uses production.
    pub xai_token_url: Arc<RwLock<Option<String>>>,
    pub current_project: Arc<RwLock<Option<ProjectInfo>>>,
    /// Atomic live-project admission shared by HTTP and desktop operations.
    pub project_exclusive: Arc<AtomicUsize>,
    /// Patch rollbacks that are running, in any game folder.
    pub rollbacks: Arc<AtomicUsize>,
    /// The step of the injection or restore that is running.
    pub file_progress: Arc<locust_core::backup::progress::Progress>,
    /// Test fixture owners drop after the database and other state fields.
    #[allow(dead_code)] // Read by unit tests; production states keep this empty.
    test_temp_dirs: std::sync::Mutex<Vec<tempfile::TempDir>>,
}

/// One in-flight xAI device login. The map key is never the raw `device_code`.
pub struct XaiPendingAuth {
    pub device: Arc<locust_providers::xai_oauth::DeviceCode>,
    pub last_poll: Option<Instant>,
}

/// A startup storage failure, retaining the affected path and original cause.
#[derive(Debug)]
pub enum StartupError {
    DataDirectory {
        path: PathBuf,
        source: std::io::Error,
    },
    ProjectDatabase {
        path: PathBuf,
        source: locust_core::error::LocustError,
    },
    GlobalMemory {
        path: PathBuf,
        source: locust_core::error::LocustError,
    },
}

impl std::fmt::Display for StartupError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::DataDirectory { path, source } => write!(
                f,
                "Cannot create data directory '{}': {source}. Check directory permissions or set LOCUST_DATA_DIR to a writable directory.",
                path.display()
            ),
            Self::ProjectDatabase { path, source } => write!(
                f,
                "Cannot open project database '{}': {source}. Check its permissions and validity, or set LOCUST_DATA_DIR to a different writable directory. Locust has not moved or replaced the database. Projects made with Locust 0.2 or later are in other files: if this one is damaged, rename it, do not delete it, and start Locust again.",
                path.display()
            ),
            Self::GlobalMemory { path, source } => write!(
                f,
                "Cannot initialize translation memory for '{}' even with an in-memory fallback: {source}. Check available system resources.",
                path.display()
            ),
        }
    }
}

impl std::error::Error for StartupError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::DataDirectory { source, .. } => Some(source),
            Self::ProjectDatabase { source, .. } | Self::GlobalMemory { source, .. } => {
                Some(source)
            }
        }
    }
}

/// Create production AppState with persistent storage in the user data directory.
pub fn create_app_state() -> Result<Arc<AppState>, StartupError> {
    create_app_state_in(&AppConfig::config_dir())
}

fn create_app_state_in(data_dir: &Path) -> Result<Arc<AppState>, StartupError> {
    std::fs::create_dir_all(data_dir).map_err(|source| StartupError::DataDirectory {
        path: data_dir.to_path_buf(),
        source,
    })?;

    let db_path = data_dir.join("project.db");
    let db =
        Arc::new(
            Database::open(&db_path).map_err(|source| StartupError::ProjectDatabase {
                path: db_path,
                source,
            })?,
        );
    let glossary = Arc::new(Glossary::new(db.clone()));
    let backup_root = locust_core::backup::configured_backup_root(data_dir.to_path_buf());
    std::fs::create_dir_all(&backup_root).ok();

    // Startup never prunes: project DB recordings may reference any backup; users delete in Settings → Data.

    let config_path = data_dir.join("config.json");
    let (config, config_load_failed) = config_persistence::load_startup_config(&config_path);
    let format_registry = locust_formats::default_registry();
    let provider_registry = locust_providers::default_registry(&config);

    let memory_path = data_dir.join("global_memory.db");
    let (global_memory, global_memory_degraded) = match GlobalMemoryDb::open(&memory_path) {
        Ok(memory) => (memory, None),
        Err(source) => {
            let reason = source.to_string().chars().take(512).collect::<String>();
            tracing::warn!(path = %memory_path.display(), %reason,
                "Saved global memory is unavailable; using empty temporary memory");
            // Preserve the failed file for recovery; never remove or replace it.
            let memory =
                GlobalMemoryDb::open_in_memory().map_err(|source| StartupError::GlobalMemory {
                    path: memory_path.clone(),
                    source,
                })?;
            (
                memory,
                Some(MemoryDegradation {
                    path: memory_path,
                    reason,
                }),
            )
        }
    };

    Ok(Arc::new(AppState {
        text_fit_cache: Arc::new(std::sync::Mutex::new(Default::default())),
        format_registry: Arc::new(format_registry),
        provider_registry: Arc::new(RwLock::new(provider_registry)),
        db,
        glossary,
        config: Arc::new(RwLock::new(config)),
        config_path,
        config_load_failed,
        backup_manager: Arc::new(BackupManager::new(backup_root)),
        global_memory: Arc::new(global_memory),
        global_memory_degraded,
        active_jobs: Arc::new(DashMap::new()),
        xai_pending: Arc::new(DashMap::new()),
        xai_device_code_url: Arc::new(RwLock::new(None)),
        xai_token_url: Arc::new(RwLock::new(None)),
        current_project: Arc::new(RwLock::new(None)),
        project_exclusive: Arc::new(AtomicUsize::new(0)),
        rollbacks: Arc::new(AtomicUsize::new(0)),
        file_progress: Arc::default(),
        test_temp_dirs: std::sync::Mutex::new(Vec::new()),
    }))
}

pub fn create_test_state() -> Arc<AppState> {
    create_test_state_inner(Arc::new(Database::open_in_memory().unwrap()))
}

/// Test state whose project database lives at `db_path` — for integration
/// tests that must verify persisted side effects (e.g., the injection
/// recording `locust patch` packs from) by reopening the same file after a
/// request completes.
pub fn create_test_state_with_db(db_path: &std::path::Path) -> Arc<AppState> {
    create_test_state_inner(Arc::new(Database::open(db_path).unwrap()))
}

fn create_test_state_inner(db: Arc<Database>) -> Arc<AppState> {
    let glossary = Arc::new(Glossary::new(db.clone()));
    let backup_root_guard = tempfile::Builder::new()
        .prefix("locust_srv_")
        .tempdir()
        .unwrap();
    let backup_root = backup_root_guard.path().to_path_buf();
    let format_registry = locust_formats::default_registry();
    let config = AppConfig::default();
    let provider_registry = locust_providers::default_registry(&config);

    Arc::new(AppState {
        text_fit_cache: Arc::new(std::sync::Mutex::new(Default::default())),
        format_registry: Arc::new(format_registry),
        provider_registry: Arc::new(RwLock::new(provider_registry)),
        db,
        glossary,
        config: Arc::new(RwLock::new(config)),
        config_path: backup_root.join("config.json"),
        config_load_failed: false,
        backup_manager: Arc::new(BackupManager::new(backup_root.clone())),
        global_memory: Arc::new(GlobalMemoryDb::open_in_memory().unwrap()),
        global_memory_degraded: None,
        active_jobs: Arc::new(DashMap::new()),
        xai_pending: Arc::new(DashMap::new()),
        xai_device_code_url: Arc::new(RwLock::new(None)),
        xai_token_url: Arc::new(RwLock::new(None)),
        current_project: Arc::new(RwLock::new(None)),
        project_exclusive: Arc::new(AtomicUsize::new(0)),
        rollbacks: Arc::new(AtomicUsize::new(0)),
        file_progress: Arc::default(),
        test_temp_dirs: std::sync::Mutex::new(vec![backup_root_guard]),
    })
}

// ─── Loopback guard ────────────────────────────────────────────────────────
//
// Binding to 127.0.0.1 is not enough: a browser page on any site can still
// call that address, and DNS rebinding can present a foreign Host. CORS only
// hides responses, so "simple" requests (for example text/plain import) would
// still run. Refuse the request itself.

/// Which browser origins may call the API (requests without `Origin` are
/// non-browser clients and are judged by the Host check alone).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum OriginPolicy {
    /// `locust server`: the desktop webview origins plus any loopback HTTP
    /// origin with an explicit port, so a browser UI served from this machine
    /// works. Another local web app is trusted too (see RELEASE-SECURITY).
    Loopback,
    /// Desktop app: only its own webview origins; `dev_server` also admits the
    /// Vite dev server (`tauri dev`, port 1420) in debug builds.
    DesktopWebview { dev_server: bool },
}

impl OriginPolicy {
    pub fn allows(self, origin: &str) -> bool {
        let webview = matches!(
            origin,
            "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost"
        );
        match self {
            OriginPolicy::Loopback => webview || loopback_http_origin(origin),
            OriginPolicy::DesktopWebview { dev_server } => {
                webview
                    || (dev_server
                        && matches!(origin, "http://localhost:1420" | "http://127.0.0.1:1420"))
            }
        }
    }
}

fn loopback_http_origin(origin: &str) -> bool {
    let Some(authority) = origin.strip_prefix("http://") else {
        return false;
    };
    if authority
        .bytes()
        .any(|b| matches!(b, b'/' | b'?' | b'#' | b'@' | b' ' | b'\\'))
    {
        return false;
    }
    let port = if let Some(rest) = authority.strip_prefix('[') {
        let Some((addr, after)) = rest.split_once(']') else {
            return false;
        };
        if !addr.eq_ignore_ascii_case("::1") {
            return false;
        }
        let Some(port) = after.strip_prefix(':') else {
            return false;
        };
        port
    } else {
        let Some((host, port)) = authority.split_once(':') else {
            return false;
        };
        if !(host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1") {
            return false;
        }
        port
    };
    is_tcp_port(port)
}

fn host_allowed(host: &str) -> bool {
    match host_header_hostname(host) {
        Some(name) => {
            name.eq_ignore_ascii_case("localhost")
                || name == "127.0.0.1"
                || name.eq_ignore_ascii_case("::1")
        }
        None => false,
    }
}

/// Hostname from a `Host` header. Strips a numeric port and IPv6 brackets.
fn host_header_hostname(host: &str) -> Option<&str> {
    let host = host.trim();
    if host.is_empty() {
        return None;
    }
    if host.eq_ignore_ascii_case("::1") {
        return Some(host);
    }
    if let Some(rest) = host.strip_prefix('[') {
        let (addr, after) = rest.split_once(']')?;
        if addr.is_empty() {
            return None;
        }
        if after.is_empty() {
            return Some(addr);
        }
        let port = after.strip_prefix(':')?;
        if !is_tcp_port(port) {
            return None;
        }
        return Some(addr);
    }
    match host.split_once(':') {
        Some((name, port)) if !name.is_empty() && !name.contains(':') && is_tcp_port(port) => {
            Some(name)
        }
        Some(_) => None,
        None => Some(host),
    }
}

fn is_tcp_port(port: &str) -> bool {
    (1..=5).contains(&port.len())
        && port.bytes().all(|b| b.is_ascii_digit())
        && port.parse::<u16>().is_ok()
}

fn local_cors(policy: OriginPolicy) -> CorsLayer {
    // Same origin predicate as the guard. Methods are unrestricted; headers
    // include content-type (PO/XLIFF import is text/plain, JSON is application/json).
    // The desktop client reads response bodies only (`res.text()`), never
    // response headers, so nothing is exposed beyond the CORS-safelisted set.
    CorsLayer::new()
        .allow_origin(AllowOrigin::predicate(move |origin, _| {
            origin.to_str().is_ok_and(|origin| policy.allows(origin))
        }))
        .allow_methods(Any)
        .allow_headers(Any)
}

/// Browser tabs share the open project. A change names the project of its tab, so that
/// it does not go to rows with the same ids in the one that another tab opened.
async fn guard_project_of_tab(
    state: Arc<AppState>,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if let Some(expected) = request.headers().get("x-locust-database") {
        let open = state.current_project.read().await.is_some();
        let database = encode_uri_component(&state.db.path().to_string_lossy());
        if open && expected.as_bytes() != database.as_bytes() {
            let message = "another project was opened in another window; nothing was changed";
            return (StatusCode::CONFLICT, message).into_response();
        }
    }
    next.run(request).await
}

/// As the function of JavaScript.
fn encode_uri_component(text: &str) -> String {
    let mut encoded = String::new();
    for byte in text.bytes() {
        match byte {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' => encoded.push(byte.into()),
            b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')' => {
                encoded.push(byte.into())
            }
            _ => encoded.push_str(&format!("%{byte:02X}")),
        }
    }
    encoded
}

async fn guard_local_client(
    policy: OriginPolicy,
    request: axum::extract::Request,
    next: Next,
) -> Response {
    if let Some(host) = request.headers().get(axum::http::header::HOST) {
        if !host.to_str().is_ok_and(host_allowed) {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    if let Some(origin) = request.headers().get(axum::http::header::ORIGIN) {
        if !origin.to_str().is_ok_and(|origin| policy.allows(origin)) {
            return StatusCode::FORBIDDEN.into_response();
        }
    }
    next.run(request).await
}

// ─── Router ────────────────────────────────────────────────────────────────

/// Request body cap for catalog imports (PO/XLIFF/TMX text sent by the browser UI)
/// and for lists of rows (bulk edits, scoped translations). A whole project outgrows axum's 2 MB default; every
/// other route keeps it.
pub const IMPORT_BODY_LIMIT: usize = 64 << 20;

fn import_body_limit() -> axum::extract::DefaultBodyLimit {
    axum::extract::DefaultBodyLimit::max(IMPORT_BODY_LIMIT)
}

/// Router for `locust server` and tests: loopback origin policy.
pub fn create_router(state: Arc<AppState>) -> Router {
    create_router_with_origins(state, OriginPolicy::Loopback)
}

pub fn create_router_with_origins(state: Arc<AppState>, origins: OriginPolicy) -> Router {
    Router::new()
        .route("/health", get(health))
        .route("/api/formats", get(list_formats))
        .route("/api/formats/:id/modes", get(get_format_modes))
        .route("/api/providers", get(list_providers))
        .route("/api/providers/:id/health", post(provider_health))
        .route("/api/project/preflight", post(project_preflight))
        .route("/api/project/resume", post(project_resume))
        .route("/api/project/update", post(project_update))
        .route("/api/project/open", post(project_open))
        .route("/api/project/open-db", post(project_open_db))
        .route("/api/project/current", get(project_current))
        .route("/api/speakers", get(list_speakers))
        .route("/api/speakers/note", axum::routing::put(save_speaker_note))
        .route("/api/pivot", post(pivot_project))
        .route("/api/strings", get(get_strings))
        .route("/api/text-fit", post(text_fit))
        // Static paths before `:id` so "batch" / "facets" are never captured as ids.
        .route(
            "/api/strings/batch",
            post(batch_patch_strings).layer(import_body_limit()),
        )
        .route("/api/strings/facets", get(get_string_facets))
        .route("/api/strings/:id", get(get_string).patch(patch_string))
        .route("/api/strings/:id/history", get(get_string_history))
        .route("/api/strings/:id/neighbors", get(get_string_neighbors))
        .route("/api/stats", get(get_stats))
        .route("/api/stats/files", get(get_file_stats))
        .route("/api/runs", get(list_translation_runs))
        .route("/api/jobs/active", get(routes::jobs::active_jobs))
        .route("/api/file-activity", get(routes::jobs::file_activity))
        .route(
            "/api/file-activity/cancel",
            post(routes::jobs::cancel_file_activity),
        )
        .route(
            "/api/translate/start",
            post(translate_start).layer(import_body_limit()),
        )
        .route(
            "/api/translate/estimate",
            post(translate_estimate).layer(import_body_limit()),
        )
        .route("/api/translate/cancel/:job_id", post(translate_cancel))
        .route("/api/translate/ws/:job_id", get(translate_ws))
        .route("/api/inject", post(inject))
        .route("/api/inject/status", post(injection_recovery::status))
        .route("/api/inject/recover", post(injection_recovery::recover))
        .route("/api/register-lang", post(register_lang))
        .route("/api/patch/verify", post(patch_verify))
        .route("/api/patch/apply", post(patch_apply))
        .route("/api/patch/cancel/:job_id", post(patch_cancel))
        .route("/api/patch/ws/:job_id", get(patch_ws))
        .route("/api/patch/rollback", post(patch_rollback))
        .route("/api/patch/status", post(patch_status))
        .route("/api/patch/pack", post(patch_pack))
        .route("/api/patch/identity", get(patch_identity))
        .route("/api/patch/font", post(font_patch::generate))
        .route("/api/patch/recordings", get(patch_recordings))
        .route("/api/validate", post(validate))
        .route(
            "/api/validation/issues",
            get(list_validation_issues).patch(set_validation_kind_ignored),
        )
        .route("/api/validation/summary", get(validation_summary))
        .route(
            "/api/validation/issues/:id",
            axum::routing::patch(set_validation_issue_ignored),
        )
        .route("/api/glossary", get(get_glossary).post(add_glossary))
        .route("/api/glossary/:term", delete(delete_glossary))
        .route("/api/export/po", get(export_po))
        .route("/api/import/po", post(import_po).layer(import_body_limit()))
        .route("/api/export/xliff", get(export_xliff))
        .route("/api/export/tmx", get(export_tmx))
        .route("/api/export/source-language", get(export_source_language))
        .route(
            "/api/import/xliff",
            post(import_xliff).layer(import_body_limit()),
        )
        .route(
            "/api/import/tmx",
            post(import_tmx).layer(import_body_limit()),
        )
        .route(
            "/api/import/:format/preview",
            post(preview_import).layer(import_body_limit()),
        )
        .route(
            "/api/import/:format/apply",
            post(apply_import_preview).layer(import_body_limit()),
        )
        .route("/api/auth/xai/start", post(auth_xai_start))
        .route("/api/auth/xai/poll", post(auth_xai_poll))
        .route("/api/config", get(get_config).patch(patch_config))
        .route("/api/memory/stats", get(memory_stats))
        .route("/api/memory", get(list_memory).delete(clear_memory))
        .route("/api/memory/:hash/:lang_pair", delete(delete_memory_entry))
        .route("/api/memory/lang-pairs", get(memory_lang_pairs))
        .route("/api/memory/suggestions", get(memory_suggestions))
        .route("/api/backups", get(list_backups))
        .route("/api/backups/:id/restore", post(restore_backup))
        .route("/api/backups/:id", delete(delete_backup))
        .layer(middleware::from_fn({
            let state = state.clone();
            move |request, next| guard_project_of_tab(state.clone(), request, next)
        }))
        // CORS is inner so allowed preflights are answered here. The guard is
        // the last layer, so axum runs it first and refuses foreign Origin/Host
        // before a handler (or this CORS layer) can run.
        .layer(local_cors(origins))
        .layer(middleware::from_fn(move |request, next| {
            guard_local_client(origins, request, next)
        }))
        .with_state(state)
}

pub async fn start_server(state: Arc<AppState>, port: u16) -> anyhow::Result<()> {
    // Loopback only by default: patch apply/rollback take absolute filesystem
    // paths and must not be reachable from the LAN without an explicit opt-in
    // (see start_server_on). `create_router` also refuses a non-loopback Host
    // (DNS rebinding) and a foreign Origin, so another website cannot drive
    // the API even on 127.0.0.1. Desktop and CLI talk over localhost.
    start_server_on(state, format!("127.0.0.1:{port}")).await
}

/// Bind the API on an explicit address (`127.0.0.1:7842` or `0.0.0.0:7842`).
/// Prefer loopback unless the operator knowingly exposes the process.
pub async fn start_server_on(state: Arc<AppState>, addr: impl AsRef<str>) -> anyhow::Result<()> {
    let listener = tokio::net::TcpListener::bind(addr.as_ref()).await?;
    start_server_with_listener(state, listener).await
}

/// Serve an already-bound listener, preserving ownership of an OS-assigned
/// port between desktop startup and the background runtime.
pub async fn start_server_with_listener(
    state: Arc<AppState>,
    listener: tokio::net::TcpListener,
) -> anyhow::Result<()> {
    start_server_with_listener_and_origins(state, listener, OriginPolicy::Loopback).await
}

/// Serve an already-bound listener under an explicit origin policy (the
/// desktop app admits only its webview).
pub async fn start_server_with_listener_and_origins(
    state: Arc<AppState>,
    listener: tokio::net::TcpListener,
    origins: OriginPolicy,
) -> anyhow::Result<()> {
    let app = create_router_with_origins(state, origins);
    tracing::info!("Server listening on {}", listener.local_addr()?);
    axum::serve(listener, app).await?;
    Ok(())
}

pub async fn start_test_server(state: Arc<AppState>) -> (String, tokio::task::JoinHandle<()>) {
    let app = create_router(state);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let url = format!("http://{}", addr);
    let handle = tokio::spawn(async move {
        axum::serve(listener, app).await.unwrap();
    });
    (url, handle)
}

#[cfg(test)]
#[path = "../tests/common/mod.rs"]
mod test_server;

#[cfg(test)]
mod tests {
    use super::*;
    use crate::routes::test_support::*;
    use locust_core::models::ProgressEvent;
    use std::time::Duration;

    #[test]
    fn startup_reports_data_directory_path_and_preserves_existing_file() {
        let root = tempfile::tempdir().unwrap();
        let data_dir = root.path().join("profile");
        let original = b"keep this existing file";
        std::fs::write(&data_dir, original).unwrap();

        let error = create_app_state_in(&data_dir)
            .err()
            .expect("a file cannot be used as the data directory");
        assert!(matches!(
            &error,
            StartupError::DataDirectory { path, .. } if path == &data_dir
        ));
        let message = error.to_string();
        assert!(message.contains(&data_dir.display().to_string()));
        assert!(message.contains("LOCUST_DATA_DIR"));
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(std::fs::read(&data_dir).unwrap(), original);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 1);
    }

    #[test]
    fn startup_reports_corrupt_database_path_and_preserves_existing_files() {
        let root = tempfile::tempdir().unwrap();
        let db_path = root.path().join("project.db");
        let original = b"this is not a SQLite database";
        std::fs::write(&db_path, original).unwrap();
        let config_path = root.path().join("config.json");
        let config = b"{\"recent_projects\": []}";
        std::fs::write(&config_path, config).unwrap();

        let error = create_app_state_in(root.path())
            .err()
            .expect("a corrupt project database must fail startup");
        assert!(matches!(
            &error,
            StartupError::ProjectDatabase { path, .. } if path == &db_path
        ));
        let message = error.to_string();
        assert!(message.contains(&db_path.display().to_string()));
        assert!(message.contains("Check its permissions and validity"));
        assert!(std::error::Error::source(&error).is_some());
        assert_eq!(std::fs::read(&db_path).unwrap(), original);
        assert_eq!(std::fs::read(&config_path).unwrap(), config);
        assert_eq!(std::fs::read_dir(root.path()).unwrap().count(), 2);
    }

    async fn startup_memory_stats(state: Arc<AppState>) -> serde_json::Value {
        mark_project_open(&state).await;
        state
            .db
            .save_memory("project", "Hello", "Hola", "en-es")
            .await
            .unwrap();
        let (url, handle) =
            crate::test_server::start_test_server(crate::create_router(state)).await;
        let response = client()
            .get(format!("{url}/api/memory/stats"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let stats: serde_json::Value = response.json().await.unwrap();
        assert_eq!(stats["project_entries"], 1);
        let response = client()
            .get(format!("{url}/api/memory"))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        let memory: serde_json::Value = response.json().await.unwrap();
        assert_eq!(memory["total"], 1);
        assert_eq!(memory["entries"][0]["translation"], "Hola");
        handle.shutdown().await;
        stats
    }

    #[tokio::test]
    async fn startup_memory_malformed_file_reports_degradation_without_changing_bytes() {
        let root = tempfile::tempdir().unwrap();
        let memory_path = root.path().join("global_memory.db");
        let original = b"this is not a SQLite database";
        std::fs::write(&memory_path, original).unwrap();
        let state = create_app_state_in(root.path()).unwrap();
        let stats = startup_memory_stats(state).await;
        assert_eq!(std::fs::read(&memory_path).unwrap(), original);
        assert_eq!(stats["global_entries"], 0);
        assert_eq!(
            stats["degraded"]["path"],
            memory_path.to_string_lossy().as_ref()
        );
        let reason = stats["degraded"]["reason"]
            .as_str()
            .expect("opening failure must be reported");
        assert!(reason.contains("not a database"), "{reason}");
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn startup_memory_unreadable_file_reports_degradation_without_changing_bytes() {
        use std::os::windows::fs::OpenOptionsExt;
        let root = tempfile::tempdir().unwrap();
        let memory_path = root.path().join("global_memory.db");
        let memory = GlobalMemoryDb::open(&memory_path).unwrap();
        memory
            .save_memory("saved", "Saved", "Guardado", "en-es")
            .await
            .unwrap();
        drop(memory);
        let original = std::fs::read(&memory_path).unwrap();
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .share_mode(0)
            .open(&memory_path)
            .unwrap();
        let state = create_app_state_in(root.path()).unwrap();
        let stats = startup_memory_stats(state).await;
        drop(lock);
        assert_eq!(std::fs::read(&memory_path).unwrap(), original);
        assert_eq!(stats["global_entries"], 0);
        assert_eq!(
            stats["degraded"]["path"],
            memory_path.to_string_lossy().as_ref()
        );
        assert!(!stats["degraded"]["reason"].as_str().unwrap().is_empty());
        let recovered = startup_memory_stats(create_app_state_in(root.path()).unwrap()).await;
        assert!(recovered.get("degraded").is_none());
        assert_eq!(recovered["global_entries"], 1);
    }

    #[tokio::test]
    async fn startup_memory_healthy_existing_and_new_files_report_no_degradation() {
        for existing in [false, true] {
            let root = tempfile::tempdir().unwrap();
            if existing {
                let memory = GlobalMemoryDb::open(&root.path().join("global_memory.db")).unwrap();
                memory
                    .save_memory("saved", "Saved", "Guardado", "en-es")
                    .await
                    .unwrap();
            }
            let stats = startup_memory_stats(create_app_state_in(root.path()).unwrap()).await;
            assert!(stats.get("degraded").is_none());
            assert_eq!(stats["global_entries"], usize::from(existing));
        }
    }

    static DATA_DIR_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    struct DataDirRestore(Option<std::ffi::OsString>);

    impl DataDirRestore {
        fn capture() -> Self {
            Self(std::env::var_os("LOCUST_DATA_DIR"))
        }
    }

    impl Drop for DataDirRestore {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => std::env::set_var("LOCUST_DATA_DIR", value),
                None => std::env::remove_var("LOCUST_DATA_DIR"),
            }
        }
    }

    #[test]
    fn startup_keeps_all_existing_backups() {
        let _lock = DATA_DIR_LOCK.lock().unwrap();
        let _data_dir_restore = DataDirRestore::capture();
        let data_dir = tempfile::tempdir().unwrap();
        std::env::set_var("LOCUST_DATA_DIR", data_dir.path());

        let backup_manager = BackupManager::new(data_dir.path().join("backups"));
        for index in 0..6 {
            let game = data_dir.path().join(format!("game-{index}"));
            std::fs::create_dir(&game).unwrap();
            std::fs::write(game.join("story.txt"), format!("original-{index}")).unwrap();
            backup_manager.create_backup(&game).unwrap();
        }
        assert_eq!(backup_manager.list_backups().unwrap().len(), 6);
        drop(backup_manager);

        let state = create_app_state().unwrap();
        assert_eq!(state.backup_manager.list_backups().unwrap().len(), 6);
    }

    #[test]
    fn recoverable_batch_failure_keeps_job_stream_open() {
        let event = serde_json::to_value(ProgressEvent::BatchFailed {
            entry_id: None,
            error: "provider unavailable; trying fallback".into(),
        })
        .unwrap();
        assert_eq!(event["type"], "batch_failed");
        assert!(!job_event_is_terminal(&event));
        let terminal = serde_json::to_value(ProgressEvent::Failed {
            entry_id: None,
            error: "budget exhausted".into(),
        })
        .unwrap();
        assert!(job_event_is_terminal(&terminal));
    }

    #[tokio::test]
    async fn active_patch_job_for_game_ignores_finished_and_other_folders() {
        let state = create_test_state();
        let game_a_guard = tempfile::Builder::new()
            .prefix("locust_patch_a_")
            .tempdir()
            .unwrap();
        let game_a = game_a_guard.path().to_path_buf();
        let game_b_guard = tempfile::Builder::new()
            .prefix("locust_patch_b_")
            .tempdir()
            .unwrap();
        let game_b = game_b_guard.path().to_path_buf();
        std::fs::create_dir_all(&game_a).unwrap();
        std::fs::create_dir_all(&game_b).unwrap();
        let key_a = super::patch_game_key(&game_a.to_string_lossy());

        park_job_with_patch_key(
            &state,
            "done",
            JobKind::Patch,
            Some("done"),
            Some(key_a.clone()),
        );
        assert!(active_patch_job_for_game(&state, &game_a.to_string_lossy()).is_none());

        park_job_with_patch_key(&state, "live", JobKind::Patch, None, Some(key_a));
        assert_eq!(
            active_patch_job_for_game(&state, &game_a.to_string_lossy()).as_deref(),
            Some("live")
        );
        assert!(active_patch_job_for_game(&state, &game_b.to_string_lossy()).is_none());
        for (game, job) in [(&game_a, Some("live")), (&game_b, None)] {
            let request = serde_json::json!({ "game_path": game });
            let axum::Json(status) = crate::routes::patch::patch_status(
                axum::extract::State(state.clone()),
                axum::Json(serde_json::from_value(request).unwrap()),
            )
            .await
            .unwrap();
            assert_eq!(status["active_job"].as_str(), job);
        }

        let _ = std::fs::remove_dir_all(&game_a);
        let _ = std::fs::remove_dir_all(&game_b);
    }

    #[tokio::test]
    async fn run_blocking_runs_off_the_runtime_thread_and_reports_panics() {
        // `#[tokio::test]` is a current-thread runtime: blocking work run inline
        // would occupy the only thread that serves every other task.
        let runtime_thread = std::thread::current().id();
        let (worker_thread, value) = run_blocking(|| (std::thread::current().id(), 42))
            .await
            .unwrap();
        assert_ne!(worker_thread, runtime_thread);
        assert_eq!(value, 42);
        let error = run_blocking(|| -> u8 { panic!("extraction blew up") })
            .await
            .unwrap_err();
        assert!(error.starts_with("background task failed"), "{error}");
    }

    #[tokio::test]
    async fn active_jobs_lists_only_unfinished_translation_and_patch_jobs() {
        let state = create_test_state();
        assert_eq!(
            active_jobs(&state),
            ActiveJobs {
                translation: None,
                patches: vec![],
                project: false
            }
        );
        park_job_with_patch_key(
            &state,
            "t-done",
            JobKind::Translate,
            Some("completed"),
            None,
        );
        park_job_with_patch_key(
            &state,
            "p-done",
            JobKind::Patch,
            Some("done"),
            Some("a".into()),
        );
        assert_eq!(
            active_jobs(&state),
            ActiveJobs {
                translation: None,
                patches: vec![],
                project: false
            }
        );
        park_job_with_patch_key(&state, "t-live", JobKind::Translate, None, None);
        park_job_with_patch_key(&state, "p-live-b", JobKind::Patch, None, Some("b".into()));
        park_job_with_patch_key(&state, "p-live-a", JobKind::Patch, None, Some("a".into()));
        assert_eq!(
            active_jobs(&state),
            ActiveJobs {
                translation: Some("t-live".into()),
                patches: vec!["p-live-a".into(), "p-live-b".into()],
                project: false
            }
        );
        // Injecting and restoring are no jobs: they only hold the project.
        let injecting = ProjectExclusiveGuard::try_enter(&state.project_exclusive).unwrap();
        assert!(active_jobs(&state).project);
        drop(injecting);
        assert!(!active_jobs(&state).project);
        // A rollback does not stop work on the open project.
        let rollback = ProjectExclusiveGuard::enter(&state.rollbacks);
        assert!(active_jobs(&state).project);
        assert!(ProjectExclusiveGuard::try_enter(&state.project_exclusive).is_ok());
        drop(rollback);
        assert!(!active_jobs(&state).project);
    }

    #[tokio::test]
    async fn active_jobs_route_reports_running_jobs() {
        let state = create_test_state();
        park_job_with_patch_key(&state, "t-live", JobKind::Translate, None, None);
        let (url, server) =
            crate::test_server::start_test_server(crate::create_router(state)).await;
        let response = reqwest::get(format!("{url}/api/jobs/active"))
            .await
            .unwrap();
        assert_eq!(response.status(), reqwest::StatusCode::OK);
        let json: serde_json::Value = response.json().await.unwrap();
        server.shutdown().await;
        assert_eq!(
            json,
            serde_json::json!({ "translation": "t-live", "patches": [], "project": false })
        );
    }

    #[tokio::test]
    async fn bulk_text_routes_accept_bodies_above_the_default_limit_up_to_their_own() {
        let state = create_test_state();
        let (url, server) =
            crate::test_server::start_test_server(crate::create_router(state)).await;
        let client = reqwest::Client::new();
        let post = |path: &str, bytes: usize| {
            let body = serde_json::json!({
                "content": "x".repeat(bytes),
                "keep_existing": true,
            })
            .to_string();
            client
                .post(format!("{url}{path}"))
                .header("content-type", "application/json")
                .body(body)
                .send()
        };
        // A body the server refuses early shows up as 413, or (Windows) as a
        // connection the server closed while the client was still uploading.
        let too_large = |result: reqwest::Result<reqwest::Response>| match result {
            Ok(response) => response.status() == reqwest::StatusCode::PAYLOAD_TOO_LARGE,
            Err(error) => error.is_request(),
        };
        // Above axum's 2 MB default: reaches the handler (which refuses the
        // content for its own reasons), never a size refusal.
        for path in ["/api/import/po/preview", "/api/import/xliff/preview"] {
            assert!(!too_large(post(path, 3 << 20).await), "{path}");
        }
        let raw = client
            .post(format!("{url}/api/import/po"))
            .body("x".repeat(3 << 20))
            .send()
            .await;
        assert!(!too_large(raw), "/api/import/po");
        // Search and replace sends every changed row at once, and a translation of
        // selected or failed rows sends all their ids.
        for path in [
            "/api/strings/batch",
            "/api/translate/start",
            "/api/translate/estimate",
        ] {
            assert!(!too_large(post(path, 3 << 20).await), "{path}");
        }
        // The import limit itself still applies.
        assert!(too_large(
            post("/api/import/po/preview", IMPORT_BODY_LIMIT + 1).await
        ));
        // Other routes keep the default.
        let config = client
            .patch(format!("{url}/api/config"))
            .header("content-type", "application/json")
            .body(format!("{{\"pad\":\"{}\"}}", "x".repeat(3 << 20)))
            .send()
            .await;
        assert!(too_large(config), "/api/config");
        server.shutdown().await;
    }

    #[test]
    fn desktop_origin_policy_trusts_only_the_webview_and_the_dev_server() {
        let webview = [
            "tauri://localhost",
            "http://tauri.localhost",
            "https://tauri.localhost",
        ];
        let dev = ["http://localhost:1420", "http://127.0.0.1:1420"];
        let other_local_apps = [
            "http://localhost:3000",
            "http://127.0.0.1:7842",
            "http://[::1]:1420",
            "http://localhost:14200",
        ];
        let release = OriginPolicy::DesktopWebview { dev_server: false };
        let debug = OriginPolicy::DesktopWebview { dev_server: true };
        for origin in webview {
            assert!(release.allows(origin), "{origin}");
            assert!(debug.allows(origin), "{origin}");
            assert!(OriginPolicy::Loopback.allows(origin), "{origin}");
        }
        for origin in dev {
            assert!(!release.allows(origin), "{origin}");
            assert!(debug.allows(origin), "{origin}");
        }
        for origin in other_local_apps {
            assert!(!release.allows(origin), "{origin}");
            assert!(!debug.allows(origin), "{origin}");
            // `locust server` keeps serving a browser UI from any local port.
            assert!(OriginPolicy::Loopback.allows(origin), "{origin}");
        }
        for origin in ["https://example.com", "null", "http://localhost"] {
            assert!(!release.allows(origin), "{origin}");
            assert!(!OriginPolicy::Loopback.allows(origin), "{origin}");
        }
    }

    #[tokio::test]
    async fn desktop_router_refuses_other_local_origins_before_any_handler() {
        let state = create_test_state();
        let app = create_router_with_origins(
            state.clone(),
            OriginPolicy::DesktopWebview { dev_server: false },
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let patch = |origin: &'static str| {
            client
                .patch(format!("{url}/api/config"))
                .header("origin", origin)
                .json(&serde_json::json!({ "providers": { "openai": { "base_url": "http://127.0.0.1:9/v1" } } }))
                .send()
        };
        let refused = patch("http://localhost:3000").await.unwrap();
        assert_eq!(refused.status(), reqwest::StatusCode::FORBIDDEN);
        // CORS preflight and WebSocket upgrade from that origin are refused too.
        let preflight = client
            .request(reqwest::Method::OPTIONS, format!("{url}/api/config"))
            .header("origin", "http://localhost:3000")
            .header("access-control-request-method", "PATCH")
            .send()
            .await
            .unwrap();
        assert_eq!(preflight.status(), reqwest::StatusCode::FORBIDDEN);
        assert!(preflight
            .headers()
            .get("access-control-allow-origin")
            .is_none());
        let upgrade = client
            .get(format!("{url}/api/translate/ws/job-x"))
            .header("origin", "http://localhost:3000")
            .header("connection", "upgrade")
            .header("upgrade", "websocket")
            .header("sec-websocket-version", "13")
            .header("sec-websocket-key", "dGhlIHNhbXBsZSBub25jZQ==")
            .send()
            .await
            .unwrap();
        assert_eq!(upgrade.status(), reqwest::StatusCode::FORBIDDEN);
        let config = state.config.read().await;
        assert_ne!(
            config
                .providers
                .get("openai")
                .and_then(|p| p.base_url.as_deref()),
            Some("http://127.0.0.1:9/v1"),
            "a refused origin must not reach the config handler"
        );
        drop(config);
        let health = client
            .get(format!("{url}/api/jobs/active"))
            .header("origin", "http://tauri.localhost")
            .send()
            .await
            .unwrap();
        assert_eq!(health.status(), reqwest::StatusCode::OK);
        assert_eq!(
            health
                .headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("http://tauri.localhost")
        );
        server.abort();
    }

    #[test]
    fn origin_and_host_allow_lists() {
        for origin in [
            "tauri://localhost",
            "http://tauri.localhost",
            "https://tauri.localhost",
            "http://localhost:1420",
            "http://localhost:80",
            "http://127.0.0.1:7842",
            "http://127.0.0.1:1",
            "http://[::1]:1420",
            "http://[::1]:80",
        ] {
            assert!(OriginPolicy::Loopback.allows(origin), "{origin}");
        }
        for origin in [
            "https://evil.example",
            "http://evil.example",
            "http://localhost.evil.example",
            "http://localhost.evil.example:80",
            "http://127.0.0.1.evil.example",
            "http://127.0.0.1.evil.example:80",
            "null",
            "http://[::1]",
            "http://::1:1420",
            "https://localhost:1420",
            "https://127.0.0.1:1420",
            "http://localhost",
            "tauri://evil.example",
        ] {
            assert!(!OriginPolicy::Loopback.allows(origin), "{origin}");
        }

        for host in [
            "localhost",
            "localhost:1420",
            "127.0.0.1",
            "127.0.0.1:7842",
            "[::1]",
            "[::1]:1420",
            "::1",
        ] {
            assert!(host_allowed(host), "{host}");
        }
        for host in [
            "evil.example",
            "evil.example:80",
            "localhost.evil.example",
            "127.0.0.1.evil.example",
            "[::1",
            "127.0.0.1.1",
            "",
        ] {
            assert!(!host_allowed(host), "{host}");
        }
    }

    fn assert_no_acao(headers: &reqwest::header::HeaderMap) {
        assert!(
            headers.get("access-control-allow-origin").is_none(),
            "refused request must not grant CORS: {headers:?}"
        );
    }

    #[tokio::test]
    async fn foreign_origin_preflight_is_forbidden() {
        let (url, _h) = setup().await;
        let resp = client()
            .request(
                reqwest::Method::OPTIONS,
                format!("{url}/api/patch/rollback"),
            )
            .header("Origin", "https://evil.example")
            .header("Access-Control-Request-Method", "POST")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        assert_no_acao(resp.headers());
    }

    #[tokio::test]
    async fn foreign_origin_post_does_not_mutate() {
        let (url, _h, state) = setup_with_state().await;
        mark_project_open(&state).await;
        let resp = client()
            .post(format!("{url}/api/glossary"))
            .header("Origin", "https://evil.example")
            .header("Content-Type", "text/plain")
            .body(
                r#"{"term":"HP","translation":"PV","lang_pair":"en-es","context":null,"case_sensitive":false}"#,
            )
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        assert_no_acao(resp.headers());

        let resp = client()
            .get(format!("{url}/api/glossary?lang_pair=en-es"))
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        let body: Vec<serde_json::Value> = resp.json().await.unwrap();
        assert!(
            body.is_empty(),
            "foreign origin must not insert a glossary row"
        );
    }

    #[tokio::test]
    async fn tauri_origin_preflight_is_allowed() {
        let (url, _h) = setup().await;
        let resp = client()
            .request(
                reqwest::Method::OPTIONS,
                format!("{url}/api/patch/rollback"),
            )
            .header("Origin", "http://tauri.localhost")
            .header("Access-Control-Request-Method", "POST")
            .header("Access-Control-Request-Headers", "content-type")
            .send()
            .await
            .unwrap();
        assert!(resp.status().is_success(), "{}", resp.status());
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("http://tauri.localhost")
        );
        let allow_headers = resp
            .headers()
            .get("access-control-allow-headers")
            .and_then(|v| v.to_str().ok())
            .unwrap_or("");
        assert!(
            allow_headers == "*" || allow_headers.to_ascii_lowercase().contains("content-type"),
            "{allow_headers}"
        );
    }

    #[tokio::test]
    async fn request_without_origin_is_allowed() {
        let (url, _h) = setup().await;
        let health = client().get(format!("{url}/health")).send().await.unwrap();
        assert_eq!(health.status().as_u16(), 200);
        let formats = client()
            .get(format!("{url}/api/formats"))
            .send()
            .await
            .unwrap();
        assert_eq!(formats.status().as_u16(), 200);
    }

    async fn raw_http(addr: &str, request: &str) -> String {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut buf = [0u8; 2048];
        let n = tokio::time::timeout(Duration::from_secs(5), stream.read(&mut buf))
            .await
            .expect("timed out waiting for the response")
            .unwrap();
        String::from_utf8_lossy(&buf[..n]).into_owned()
    }

    #[tokio::test]
    async fn foreign_host_is_forbidden() {
        let (url, _h) = setup().await;
        let addr = url.trim_start_matches("http://");
        let text = raw_http(
            addr,
            "GET /health HTTP/1.1\r\nHost: evil.example\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert!(
            text.starts_with("HTTP/1.1 403"),
            "foreign host must be refused, got {text}"
        );
        assert!(
            !text
                .to_ascii_lowercase()
                .contains("access-control-allow-origin"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn foreign_origin_websocket_is_forbidden() {
        let (url, _h) = setup().await;
        let addr = url.trim_start_matches("http://");
        let request = format!(
            "GET /api/translate/ws/x HTTP/1.1\r\n\
             Host: {addr}\r\n\
             Origin: https://evil.example\r\n\
             Connection: Upgrade\r\n\
             Upgrade: websocket\r\n\
             Sec-WebSocket-Version: 13\r\n\
             Sec-WebSocket-Key: dGhlIHNhbXBsZSBub25jZQ==\r\n\
             \r\n"
        );
        let text = raw_http(addr, &request).await;
        assert!(
            text.starts_with("HTTP/1.1 403"),
            "foreign websocket origin must be refused, got {text}"
        );
        assert!(
            !text
                .to_ascii_lowercase()
                .contains("access-control-allow-origin"),
            "{text}"
        );
    }

    #[tokio::test]
    async fn test_cors_header_present() {
        let (url, _h) = setup().await;
        let resp = client()
            .get(format!("{url}/health"))
            .header("Origin", "http://127.0.0.1:1420")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 200);
        assert_eq!(
            resp.headers()
                .get("access-control-allow-origin")
                .and_then(|v| v.to_str().ok()),
            Some("http://127.0.0.1:1420"),
            "allowed loopback origins are echoed, not *"
        );

        let resp = client()
            .get(format!("{url}/health"))
            .header("Origin", "https://evil.example")
            .send()
            .await
            .unwrap();
        assert_eq!(resp.status().as_u16(), 403);
        assert_no_acao(resp.headers());
    }
}

#[cfg(test)]
mod exclusion_tests;
