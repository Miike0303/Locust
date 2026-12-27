use std::path::{Path, PathBuf};
use std::sync::Arc;

use serde::{Deserialize, Serialize};
use tauri::State;

use locust_core::database::{EntryFilter, GlossaryEntry, PivotResult, ProjectStats, StringFacets};
use locust_core::extraction::PluginInfo;
use locust_core::models::{OutputMode, StringEntry, StringStatus};
use locust_core::project;
use locust_core::translation::TranslationOptionsRequest;
use locust_core::validation::Validator;
use locust_server::{
    cancel_translation_job, poll_xai_device_login, remember_open_project, run_blocking,
    run_owned_project_operation, spawn_translation_job, start_xai_device_login,
    try_project_operation, update_app_config, AppState, ProjectInfo, XaiAuthPollResponse,
    XaiAuthStartResponse, INJECT_EMPTY_LANGUAGES_MESSAGE,
};

/// Wrapper so we can use Arc<AppState> as Tauri managed state
pub struct AppStateWrapper(pub Arc<AppState>);
pub struct ServerPort(pub u16);

// ─── Utility commands ───────────────────────────────────────────────────────

#[tauri::command]
pub fn get_server_port(port: State<ServerPort>) -> u16 {
    port.0
}

#[tauri::command]
pub async fn text_fit(
    request: locust_core::text_fit::TextFitRequest,
    state: State<'_, AppStateWrapper>,
) -> Result<locust_core::text_fit::TextFitResponse, String> {
    apply_text_fit(&state.0, request).await
}

async fn apply_text_fit(
    state: &AppState,
    request: locust_core::text_fit::TextFitRequest,
) -> Result<locust_core::text_fit::TextFitResponse, String> {
    locust_server::estimate_text_fit(state, request).await
}

// ─── Project commands ───────────────────────────────────────────────────────

// Plain derive is fine here — unlike `TokenStore`, every field is already
// serialized to the frontend, so `{:?}` exposes nothing new.
#[derive(Serialize, Debug)]
pub struct ProjectOpenResponse {
    pub format_id: String,
    pub format_name: String,
    pub total_strings: usize,
    pub project_path: String,
    pub project_name: String,
    pub supported_modes: Vec<OutputMode>,
    pub database_path: String,
    pub added: usize,
    pub updated: usize,
    pub stale_source_reset: usize,
    pub removed: usize,
    pub preserved_translations: usize,
    pub project_copy: Option<PathBuf>,
    pub extraction_warnings: Vec<String>,
    pub persistence_warning: Option<String>,
}

/// Advisory verification only; confirmation revalidates under the source lock.
/// Async + blocking pool: a synchronous command would scan the game folder on
/// the main thread and freeze the window.
#[tauri::command]
pub async fn preflight_project_open(
    game_path: String,
    format: Option<String>,
    state: State<'_, AppStateWrapper>,
) -> Result<project::ProjectOpenPreflight, String> {
    let registry = state.0.format_registry.clone();
    run_blocking(move || {
        project::preflight_project_open(&registry, Path::new(&game_path), format.as_deref())
    })
    .await?
    .map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn resume_project(
    database_path: String,
    game_path: String,
    format_id: String,
    state: State<'_, AppStateWrapper>,
) -> Result<ProjectOpenResponse, String> {
    apply_saved_project(&state.0, database_path, game_path, format_id, true).await
}

/// Take a saved project to a new version of its game.
#[tauri::command]
pub async fn update_project(
    database_path: String,
    game_path: String,
    new_game_path: String,
    format_id: String,
    state: State<'_, AppStateWrapper>,
) -> Result<ProjectOpenResponse, String> {
    apply_update_project(&state.0, database_path, game_path, new_game_path, format_id).await
}

#[tauri::command]
pub async fn open_project(
    path: String,
    format_id: Option<String>,
    prefer_saved: Option<bool>,
    state: State<'_, AppStateWrapper>,
) -> Result<ProjectOpenResponse, String> {
    apply_open_project(&state.0, path, format_id, prefer_saved.unwrap_or(false)).await
}

async fn apply_open_project(
    s: &Arc<AppState>,
    path: String,
    format_id: Option<String>,
    prefer_saved: bool,
) -> Result<ProjectOpenResponse, String> {
    let s = s.clone();
    let exclusive = try_project_operation(&s)?;
    run_owned_project_operation(exclusive, async move {
        let open_state = s.clone();
        let outcome = run_blocking(move || {
            let raw_path = PathBuf::from(&path);
            let (db, registry) = (&open_state.db, &open_state.format_registry);
            if prefer_saved {
                project::open_recent_project(db, registry, &raw_path, format_id.as_deref())
            } else {
                project::open_project(db, registry, &raw_path, format_id.as_deref())
            }
        })
        .await?
        .map_err(|e| e.to_string())?;

        let persistence_warning = remember_open_project(&s, &outcome, true).await;
        {
            let mut proj = s.current_project.write().await;
            *proj = Some(ProjectInfo {
                path: outcome.project_path.clone(),
                format_id: outcome.format_id.clone(),
                name: outcome.project_name.clone(),
                extraction_warnings: outcome.extraction_warnings.clone(),
                database_path: Some(outcome.database_path.clone()),
                supported_modes: outcome.supported_modes.clone(),
                persistence_warning: persistence_warning.clone(),
            });
        }

        Ok(ProjectOpenResponse {
            format_id: outcome.format_id,
            format_name: outcome.format_name,
            total_strings: outcome.total_strings,
            project_path: outcome.project_path.to_string_lossy().into_owned(),
            project_name: outcome.project_name,
            supported_modes: outcome.supported_modes,
            database_path: outcome.database_path.to_string_lossy().into_owned(),
            added: outcome.added,
            updated: outcome.updated,
            stale_source_reset: outcome.stale_source_reset,
            removed: outcome.removed,
            preserved_translations: outcome.preserved_translations,
            project_copy: outcome.project_copy,
            extraction_warnings: outcome.extraction_warnings,
            persistence_warning,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn apply_open_project_db(
    s: &Arc<AppState>,
    database_path: String,
    game_path: String,
    format_id: String,
) -> Result<ProjectOpenResponse, String> {
    apply_saved_project(s, database_path, game_path, format_id, false).await
}

async fn apply_saved_project(
    s: &Arc<AppState>,
    database_path: String,
    game_path: String,
    format_id: String,
    verified_resume: bool,
) -> Result<ProjectOpenResponse, String> {
    let open = if verified_resume {
        project::open_verified_saved_project
    } else {
        project::open_project_db
    };
    switch_project(s, move |state| {
        open(
            &state.db,
            &state.format_registry,
            Path::new(&database_path),
            Path::new(&game_path),
            &format_id,
        )
    })
    .await
}

async fn apply_update_project(
    s: &Arc<AppState>,
    database_path: String,
    game_path: String,
    new_game_path: String,
    format_id: String,
) -> Result<ProjectOpenResponse, String> {
    switch_project(s, move |state| {
        let update = project::GameUpdate {
            database_path: Path::new(&database_path),
            old_game: Path::new(&game_path),
            new_game: Path::new(&new_game_path),
            format_id: &format_id,
        };
        project::update_project(&state.db, &state.format_registry, &update)
    })
    .await
}

/// Run `open` as the only project operation; its result is the project on screen.
async fn switch_project(
    s: &Arc<AppState>,
    open: impl FnOnce(&AppState) -> locust_core::error::Result<project::ProjectOpenOutcome>
        + Send
        + 'static,
) -> Result<ProjectOpenResponse, String> {
    let s = s.clone();
    let exclusive = try_project_operation(&s)?;
    run_owned_project_operation(exclusive, async move {
        let open_state = s.clone();
        let outcome = run_blocking(move || open(&open_state))
            .await?
            .map_err(|e| e.to_string())?;

        let persistence_warning = remember_open_project(&s, &outcome, true).await;
        {
            let mut proj = s.current_project.write().await;
            *proj = Some(ProjectInfo {
                path: outcome.project_path.clone(),
                format_id: outcome.format_id.clone(),
                name: outcome.project_name.clone(),
                extraction_warnings: outcome.extraction_warnings.clone(),
                database_path: Some(outcome.database_path.clone()),
                supported_modes: outcome.supported_modes.clone(),
                persistence_warning: persistence_warning.clone(),
            });
        }

        Ok(ProjectOpenResponse {
            format_id: outcome.format_id,
            format_name: outcome.format_name,
            total_strings: outcome.total_strings,
            project_path: outcome.project_path.to_string_lossy().into_owned(),
            project_name: outcome.project_name,
            supported_modes: outcome.supported_modes,
            database_path: outcome.database_path.to_string_lossy().into_owned(),
            added: outcome.added,
            updated: outcome.updated,
            stale_source_reset: outcome.stale_source_reset,
            removed: outcome.removed,
            preserved_translations: outcome.preserved_translations,
            project_copy: outcome.project_copy,
            extraction_warnings: outcome.extraction_warnings,
            persistence_warning,
        })
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Open an existing Locust project database without extracting or merging.
#[tauri::command]
pub async fn open_project_db(
    database_path: String,
    game_path: String,
    format_id: String,
    state: State<'_, AppStateWrapper>,
) -> Result<ProjectOpenResponse, String> {
    apply_open_project_db(&state.0, database_path, game_path, format_id).await
}

// ─── Format & Provider commands ─────────────────────────────────────────────

#[tauri::command]
pub fn get_formats(state: State<AppStateWrapper>) -> Vec<PluginInfo> {
    format_list(&state.0)
}

fn format_list(state: &Arc<AppState>) -> Vec<PluginInfo> {
    state.format_registry.list()
}

#[tauri::command]
pub async fn get_providers(
    state: State<'_, AppStateWrapper>,
) -> Result<Vec<serde_json::Value>, String> {
    let reg = state.0.provider_registry.read().await;
    Ok(
        serde_json::to_value(locust_providers::list_providers_for_api(&reg))
            .unwrap_or_default()
            .as_array()
            .cloned()
            .unwrap_or_default(),
    )
}

// ─── String commands ────────────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct StringsFilter {
    pub status: Option<String>,
    pub file_path: Option<String>,
    pub tag: Option<String>,
    pub search: Option<String>,
    pub limit: Option<usize>,
    pub offset: Option<usize>,
}

#[derive(Serialize)]
pub struct StringsResponse {
    pub entries: Vec<StringEntry>,
    pub total: usize,
    pub offset: usize,
    pub limit: usize,
}

#[tauri::command]
pub async fn get_stats(state: State<'_, AppStateWrapper>) -> Result<ProjectStats, String> {
    if state.0.current_project.read().await.is_none() {
        return Ok(ProjectStats::default());
    }
    state.0.db.get_stats().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn get_strings(
    filter: StringsFilter,
    state: State<'_, AppStateWrapper>,
) -> Result<StringsResponse, String> {
    let limit = filter.limit.unwrap_or(100);
    let offset = filter.offset.unwrap_or(0);
    if state.0.current_project.read().await.is_none() {
        return Ok(StringsResponse {
            entries: vec![],
            total: 0,
            offset,
            limit,
        });
    }

    let status = filter.status.and_then(|s| s.parse::<StringStatus>().ok());

    let entry_filter = EntryFilter {
        status,
        file_path: filter.file_path,
        tag: filter.tag,
        search: filter.search,
        limit: Some(limit),
        offset: Some(offset),
    };
    let (entries, total) = state
        .0
        .db
        .get_entries_page(&entry_filter)
        .map_err(|e| e.to_string())?;

    Ok(StringsResponse {
        entries,
        total,
        offset,
        limit,
    })
}

#[tauri::command]
pub async fn get_string_facets(state: State<'_, AppStateWrapper>) -> Result<StringFacets, String> {
    if state.0.current_project.read().await.is_none() {
        return Ok(StringFacets::default());
    }
    state.0.db.get_string_facets().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn list_injection_recordings(
    state: State<'_, AppStateWrapper>,
) -> Result<Vec<Option<String>>, String> {
    if state.0.current_project.read().await.is_none() {
        return Ok(vec![]);
    }
    state.0.db.list_recorded_langs().map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn run_pivot(
    output_path: String,
    require_complete: Option<bool>,
    state: State<'_, AppStateWrapper>,
) -> Result<PivotResult, String> {
    apply_run_pivot(&state.0, output_path, require_complete).await
}

async fn apply_run_pivot(
    s: &Arc<AppState>,
    output_path: String,
    require_complete: Option<bool>,
) -> Result<PivotResult, String> {
    let exclusive = try_project_operation(s)?;
    if s.current_project.read().await.is_none() {
        return Err("no project open".into());
    }
    let db = s.db.clone();
    run_blocking(move || {
        let _exclusive = exclusive;
        let output = PathBuf::from(output_path);
        if require_complete.unwrap_or(false) {
            db.pivot_to_complete(&output)
        } else {
            db.pivot_to(&output)
        }
    })
    .await?
    .map_err(|e| e.to_string())
}

#[derive(Deserialize)]
pub struct PatchStringReq {
    pub translation: Option<String>,
    pub status: Option<StringStatus>,
    #[serde(
        default,
        deserialize_with = "locust_core::database::deserialize_expected_translation"
    )]
    pub expected_translation: Option<Option<String>>,
}

#[tauri::command]
pub async fn patch_string(
    id: String,
    data: PatchStringReq,
    state: State<'_, AppStateWrapper>,
) -> Result<StringEntry, String> {
    let s = state.0.clone();
    let exclusive = try_project_operation(&s)?;
    run_owned_project_operation(exclusive, async move {
        if s.current_project.read().await.is_none() {
            return Err("no project open".into());
        }
        apply_string_patch(&s.db, &id, data).await
    })
    .await
    .map_err(|e| e.to_string())?
}

async fn apply_string_patch(
    db: &locust_core::database::Database,
    id: &str,
    data: PatchStringReq,
) -> Result<StringEntry, String> {
    if let Some(ref translation) = data.translation {
        let outcome = db
            .save_translation_and_status_if_unchanged(
                id,
                translation,
                "manual",
                data.status,
                data.expected_translation,
            )
            .await
            .map_err(|e| e.to_string())?;
        if outcome == locust_core::database::TranslationSaveOutcome::Conflict {
            return Err(locust_core::database::TRANSLATION_CONFLICT_MESSAGE.into());
        }
    } else if let Some(ref status) = data.status {
        let outcome = db
            .update_entry_status_guarded(id, status.clone(), data.expected_translation)
            .await
            .map_err(|e| e.to_string())?;
        if outcome == locust_core::database::TranslationSaveOutcome::Conflict {
            return Err(locust_core::database::TRANSLATION_CONFLICT_MESSAGE.into());
        }
    }
    db.get_entry(id)
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "entry not found".to_string())
}

pub type BatchPatchItem = locust_core::database::TranslationBatchItem;

#[derive(Deserialize)]
pub struct BatchPatchReq {
    pub updates: Vec<BatchPatchItem>,
    #[serde(default = "default_batch_provider")]
    pub provider: String,
}

fn default_batch_provider() -> String {
    "manual".into()
}

/// Bulk translation updates in one SQLite transaction (search-replace).
#[tauri::command]
pub async fn batch_patch_strings(
    data: BatchPatchReq,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    if data.updates.len() > 50_000 {
        return Err("batch too large (max 50000 updates)".into());
    }
    let s = state.0.clone();
    let exclusive = try_project_operation(&s)?;
    run_owned_project_operation(exclusive, async move {
        if s.current_project.read().await.is_none() {
            return Err("no project open".into());
        }
        let report =
            s.db.save_translations_batch_if_unchanged(data.updates, &data.provider)
                .await
                .map_err(|e| e.to_string())?;
        Ok(serde_json::json!(report))
    })
    .await
    .map_err(|e| e.to_string())?
}

// ─── Translation commands ───────────────────────────────────────────────────

#[derive(Deserialize)]
pub struct TranslateParams {
    pub provider_id: String,
    #[serde(default)]
    pub fallback_provider_ids: Option<Vec<String>>,
    pub options: TranslationOptionsRequest,
}

#[tauri::command]
pub async fn start_translation(
    params: TranslateParams,
    state: State<'_, AppStateWrapper>,
) -> Result<String, String> {
    spawn_translation_job(
        &state.0,
        params.provider_id,
        params.fallback_provider_ids,
        params.options,
    )
    .await
}

#[tauri::command]
pub async fn cancel_translation(
    job_id: String,
    state: State<'_, AppStateWrapper>,
) -> Result<(), String> {
    cancel_translation_job(&state.0, &job_id)
}

// ─── Validation & Injection ─────────────────────────────────────────────────

#[tauri::command]
pub async fn run_validation(
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    apply_run_validation(&state.0).await
}

async fn apply_run_validation(s: &Arc<AppState>) -> Result<serde_json::Value, String> {
    let s = s.clone();
    // Same exclusive as HTTP validate: issue writes must not race Database::reopen.
    let exclusive = try_project_operation(&s)?;
    run_owned_project_operation(exclusive, async move {
        if s.current_project.read().await.is_none() {
            return Err("no project open".into());
        }
        let entries =
            s.db.get_entries(&EntryFilter::default())
                .map_err(|e| e.to_string())?;
        let validation = Validator::validate_and_save(&entries, &s.db)
            .await
            .map_err(|e| e.to_string())?;

        let game_path = s
            .current_project
            .read()
            .await
            .as_ref()
            .map(|p| p.path.clone());
        let font_audit = locust_server::audit_project_fonts(game_path, entries).await;
        let font_suggestions =
            locust_core::font_validation::suggestions_for_font_reports(&font_audit.fonts);

        Ok(serde_json::json!({
            "validation": validation,
            "fonts": font_audit.fonts,
            "font_issues": font_audit.issues,
            "font_limitations": locust_core::font_validation::FONT_COVERAGE_LIMITATION,
            "font_suggestions": font_suggestions,
        }))
    })
    .await
    .map_err(|e| e.to_string())?
}

/// Export current project translations to a PO, XLIFF or restricted TMX file.
/// Frontend picks the path via the native save dialog.
#[allow(clippy::too_many_arguments)]
#[tauri::command]
pub async fn export_translations(
    format: String,
    lang: String,
    path: String,
    file: Option<String>,
    status: Option<Vec<String>>,
    source_lang: Option<String>,
    expected_database: Option<PathBuf>,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    apply_export_translations(
        &state.0,
        format,
        lang,
        path,
        file,
        status,
        source_lang,
        expected_database,
    )
    .await
}

#[allow(clippy::too_many_arguments)]
async fn apply_export_translations(
    s: &Arc<AppState>,
    format: String,
    lang: String,
    path: String,
    file: Option<String>,
    status: Option<Vec<String>>,
    source_lang: Option<String>,
    expected_database: Option<PathBuf>,
) -> Result<serde_json::Value, String> {
    let _exclusive = try_project_operation(s)?;
    let project_guard = s.current_project.read().await;
    let project = project_guard.as_ref().ok_or("no project open")?;
    if let Some(expected) = expected_database.as_deref() {
        let database = project
            .database_path
            .as_deref()
            .unwrap_or(Path::new(":memory:"));
        // The reservation keeps the same connection through the destination write.
        if expected != database || expected != s.db.path() {
            return Err("project changed before export; retry".into());
        }
    }
    drop(project_guard);
    let scope = locust_core::export::ExportScope::parse(file, status.as_deref())?;
    let entries = scope.entries(&s.db).map_err(|e| e.to_string())?;
    if entries.is_empty() {
        return Err("no entries to export".into());
    }
    let source = if let Some(source) = source_lang.filter(|_| format != "po") {
        source
    } else if format == "tmx" {
        return Err("missing field `source_lang`".into());
    } else {
        let default_source = s.config.read().await.default_source_lang.clone();
        s.db.resolve_export_source_lang(&lang, &default_source)
            .map_err(|e| e.to_string())?
    };
    let body = match format.as_str() {
        "po" => locust_core::export::export_po(&entries, &source, &lang),
        "xliff" => locust_core::export::export_xliff(&entries, &source, &lang),
        "tmx" => {
            locust_core::export::export_tmx(&entries, &source, &lang).map_err(|e| e.to_string())?
        }
        other => return Err(format!("unknown export format: {other}")),
    };
    let out = PathBuf::from(&path);
    locust_core::export::check_export_destination(&out, &s.db.path()).map_err(|e| e.to_string())?;
    if let Some(parent) = out.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(|e| e.to_string())?;
        }
    }
    locust_core::export::write_file_atomically(&out, |file| {
        use std::io::Write;
        file.write_all(body.as_bytes())
    })
    .map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "path": path,
        "format": format,
        "lang": lang,
        "entries": entries.len(),
        "bytes": body.len(),
    }))
}

/// Preview a reviewer catalog without modifying the open project.
#[tauri::command]
pub async fn preview_import_translations(
    format: String,
    path: String,
    keep_existing: bool,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    preview_import_file(&state.0, format, path, keep_existing).await
}

async fn preview_import_file(
    s: &Arc<AppState>,
    format: String,
    path: String,
    keep_existing: bool,
) -> Result<serde_json::Value, String> {
    let content = locust_core::export::read_catalog(Path::new(&path)).map_err(|e| e.to_string())?;
    let preview = locust_server::preview_catalog(s.clone(), format, content, keep_existing)
        .await
        .map_err(|(_, message)| message)?;
    serde_json::to_value(preview).map_err(|e| e.to_string())
}

/// Apply only the exact catalog and affected rows reviewed by the translator.
#[tauri::command]
pub async fn apply_import_preview(
    format: String,
    path: String,
    keep_existing: bool,
    plan_token: String,
    allow_undeclared_language: Option<bool>,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    apply_import_file_preview(
        &state.0,
        format,
        path,
        keep_existing,
        plan_token,
        allow_undeclared_language.unwrap_or(false),
    )
    .await
}

async fn apply_import_file_preview(
    s: &Arc<AppState>,
    format: String,
    path: String,
    keep_existing: bool,
    plan_token: String,
    allow_undeclared_language: bool,
) -> Result<serde_json::Value, String> {
    let content = std::fs::read_to_string(&path).map_err(|error| {
        format!(
            "stale import plan; catalog could not be read. Preview again before applying. {error}"
        )
    })?;
    locust_server::apply_catalog_preview(
        s.clone(),
        format,
        content,
        keep_existing,
        plan_token,
        allow_undeclared_language,
    )
    .await
    .map_err(|(_, message)| message)
}

/// Compatibility import; the desktop UI uses preview and token-checked apply.
#[tauri::command]
pub async fn import_translations(
    format: String,
    path: String,
    allow_undeclared_language: Option<bool>,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    apply_import_translations(
        &state.0,
        format,
        path,
        allow_undeclared_language.unwrap_or(false),
    )
    .await
}

async fn apply_import_translations(
    s: &Arc<AppState>,
    format: String,
    path: String,
    allow_undeclared_language: bool,
) -> Result<serde_json::Value, String> {
    let content = locust_core::export::read_catalog(Path::new(&path)).map_err(|e| e.to_string())?;
    if content.trim().is_empty() {
        return Err("import file is empty".into());
    }
    let preview = locust_server::preview_catalog(s.clone(), format.clone(), content.clone(), false)
        .await
        .map_err(|(_, message)| message)?;
    let mut result = locust_server::apply_catalog_preview(
        s.clone(),
        format.clone(),
        content,
        false,
        preview.plan_token,
        allow_undeclared_language,
    )
    .await
    .map_err(|(_, message)| message)?;
    result["path"] = path.into();
    result["format"] = format.into();
    Ok(result)
}

#[derive(Deserialize)]
pub struct InjectParams {
    pub project_path: String,
    pub format_id: String,
    /// Ignored when `direct` is true.
    #[serde(default)]
    pub mode: Option<OutputMode>,
    pub languages: Vec<String>,
    pub output_dir: Option<String>,
    /// CLI `--direct`: in-place inject + recording for patch pack.
    #[serde(default)]
    pub direct: bool,
    /// Opt-in known-capacity preflight, supported only for Replace copies.
    #[serde(default)]
    pub require_binary_slot_fit: bool,
}

/// Unblocking advice attached to a containment failure when recording an
/// injection made through the desktop app. The app cannot know the exact
/// paths the user's shell will use, so it names the shape of the working
/// command rather than a copy-pasteable line.
const INJECT_RECORD_REMEDY: &str =
    "Restore the original game files from the backup listed above (or from a \
     clean copy) first — this engine writes translations into the ORIGINAL \
     tree, and a re-run against the mutated tree writes and records nothing. \
     Then record the injection with the CLI's direct mode: locust inject \
     <game folder> -P <project db> --direct -l <lang> — `locust patch` packs \
     from that recording.";

#[tauri::command]
pub async fn run_inject(
    params: InjectParams,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    apply_run_inject(params, &state.0).await
}

async fn apply_run_inject(
    params: InjectParams,
    s: &Arc<AppState>,
) -> Result<serde_json::Value, String> {
    // Same guard as CLI/server: empty languages used to return success with
    // zero work and zero recording — a silent no-op that breaks `locust patch`.
    if params.languages.is_empty() {
        return Err(INJECT_EMPTY_LANGUAGES_MESSAGE.to_string());
    }
    if params.require_binary_slot_fit
        && (params.direct
            || params
                .mode
                .as_ref()
                .is_some_and(|mode| *mode != OutputMode::Replace))
    {
        return Err("require_binary_slot_fit is supported only for Replace mode".into());
    }
    let s = s.clone();
    let exclusive = try_project_operation(&s)?;

    if params.direct {
        if s.current_project.read().await.is_none() {
            return Err("no project open".into());
        }
        let game_path = PathBuf::from(&params.project_path);
        let format_id = params.format_id.clone();
        let languages = params.languages.clone();
        let registry = s.format_registry.clone();
        let db = s.db.clone();
        let backup = s.backup_manager.clone();
        let progress = s.file_progress.clone();
        let report = tokio::task::spawn_blocking(move || {
            let _exclusive = exclusive;
            locust_core::backup::progress::track_cancellable(&progress, || {
                locust_core::extraction::inject_direct(
                    &registry, &db, &backup, &game_path, &format_id, &languages,
                )
            })
        })
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
        return serde_json::to_value(report).map_err(|e| e.to_string());
    }

    run_owned_project_operation(exclusive, async move {
        if s.current_project.read().await.is_none() {
            return Err("no project open".into());
        }
        let mode = params.mode.unwrap_or(OutputMode::Replace);
        let injector = locust_core::extraction::MultiLangInjector::new(
            s.format_registry.clone(),
            s.db.clone(),
            s.backup_manager.clone(),
        );
        let (tx, mut rx) = tokio::sync::mpsc::channel(100);
        tokio::spawn(async move { while rx.recv().await.is_some() {} });

        let languages = params.languages.clone();
        // Backing up, copying and writing a game takes minutes without an await.
        let runtime = tokio::runtime::Handle::current();
        let progress = s.file_progress.clone();
        let report = run_blocking(move || {
            let path = PathBuf::from(&params.project_path);
            let injected = injector.inject_with_options(
                &path,
                &params.format_id,
                locust_core::extraction::MultiLangInjectionOptions {
                    mode,
                    require_binary_slot_fit: params.require_binary_slot_fit,
                },
                params.languages,
                params.output_dir.map(PathBuf::from),
                tx,
            );
            locust_core::backup::progress::track_cancellable(&progress, || {
                runtime.block_on(injected)
            })
        })
        .await?
        .map_err(|e| e.to_string())?;

        // Persist what each language's injection wrote — `locust patch` packs
        // exclusively from this recording, so an inject seam that skips it
        // produces projects that can never be packed. Attach outcomes so the UI
        // can refuse a success toast on NothingRecorded / KeptPrevious.
        let outcomes = locust_core::extraction::record_multilang_injection(
            &s.db,
            &report,
            &languages,
            &|_lang| INJECT_RECORD_REMEDY.to_string(),
        )
        .map_err(|e| e.to_string())?;

        let mut body = serde_json::to_value(report).map_err(|e| e.to_string())?;
        if let Some(obj) = body.as_object_mut() {
            obj.insert(
                "outcomes".into(),
                serde_json::to_value(outcomes).map_err(|e| e.to_string())?,
            );
        }
        Ok(body)
    })
    .await
    .map_err(|e| e.to_string())?
}

#[derive(Deserialize)]
pub struct RegisterLangParams {
    pub game_path: String,
    pub lang: String,
    pub label: String,
}

/// Register a language in RM MZ multi-lang UI (Iavra / VisuMZ / Map choices).
/// Same as CLI `locust register-lang`. Mutates game files; writes `*.bak-locust`.
#[tauri::command]
pub async fn register_lang(
    params: RegisterLangParams,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    let game_path = PathBuf::from(params.game_path.trim());
    if params.game_path.trim().is_empty() || !game_path.is_dir() {
        return Err(format!(
            "game_path must be an existing directory (got {:?})",
            params.game_path
        ));
    }
    let lang = params.lang;
    let label = params.label;
    let guard = try_project_operation(&state.0)?;
    let db = state
        .0
        .current_project
        .read()
        .await
        .as_ref()
        .map(|_| state.0.db.clone());
    let report = tokio::task::spawn_blocking(move || {
        let _guard = guard;
        locust_formats::rpgmaker_lang::register_language_with_db(
            &game_path,
            &lang,
            &label,
            db.as_deref(),
        )
    })
    .await
    .map_err(|e| e.to_string())?
    .map_err(|e| e.to_string())?;
    serde_json::to_value(report).map_err(|e| e.to_string())
}

// ─── xAI device-code login ──────────────────────────────────────────────────

#[tauri::command]
pub async fn xai_auth_start(
    state: State<'_, AppStateWrapper>,
) -> Result<XaiAuthStartResponse, String> {
    start_xai_device_login(&state.0).await
}

#[tauri::command]
pub async fn xai_auth_poll(
    handle: String,
    state: State<'_, AppStateWrapper>,
) -> Result<XaiAuthPollResponse, String> {
    poll_xai_device_login(&state.0, &handle).await
}

// ─── Config ─────────────────────────────────────────────────────────────────

#[tauri::command]
pub async fn get_config(state: State<'_, AppStateWrapper>) -> Result<serde_json::Value, String> {
    Ok(locust_server::public_app_config(&state.0).await)
}

#[tauri::command]
pub async fn save_config(
    partial: serde_json::Value,
    state: State<'_, AppStateWrapper>,
) -> Result<serde_json::Value, String> {
    update_app_config(&state.0, partial)
        .await
        .map_err(|(_, message)| message)
}

// ─── Backups & Glossary ─────────────────────────────────────────────────────

/// Reads every backup manifest from disk: async + blocking pool, not the main thread.
#[tauri::command]
pub async fn get_backups(
    state: State<'_, AppStateWrapper>,
    report: Option<bool>,
) -> Result<serde_json::Value, String> {
    let manager = state.0.backup_manager.clone();
    run_blocking(move || backup_response(&manager, report.unwrap_or(false))).await?
}

fn backup_response(
    manager: &locust_core::backup::BackupManager,
    report: bool,
) -> Result<serde_json::Value, String> {
    if report {
        let listing = manager.list_backups_report().map_err(|e| e.to_string())?;
        let unreadable: Vec<_> = listing
            .unreadable
            .into_iter()
            .chain(listing.unfinished)
            .map(|(id, error)| serde_json::json!({"id": id, "error": error}))
            .collect();
        Ok(serde_json::json!({"entries": listing.entries, "unreadable": unreadable}))
    } else {
        serde_json::to_value(manager.list_backups().map_err(|e| e.to_string())?)
            .map_err(|e| e.to_string())
    }
}

#[tauri::command]
pub async fn get_glossary(
    lang_pair: String,
    state: State<'_, AppStateWrapper>,
) -> Result<Vec<GlossaryEntry>, String> {
    apply_get_glossary(&state.0, &lang_pair).await
}

async fn apply_get_glossary(s: &AppState, lang_pair: &str) -> Result<Vec<GlossaryEntry>, String> {
    if s.current_project.read().await.is_none() {
        return Err("no project open".into());
    }
    s.glossary.get_all(lang_pair).map_err(|e| e.to_string())
}

#[tauri::command]
pub async fn add_glossary_entry(
    entry: GlossaryEntry,
    expected_database: Option<PathBuf>,
    expected_entry: Option<GlossaryEntry>,
    state: State<'_, AppStateWrapper>,
) -> Result<(), String> {
    apply_add_glossary_entry(
        &state.0,
        &entry,
        expected_database.as_deref(),
        expected_entry.as_ref(),
    )
    .await
}

async fn apply_add_glossary_entry(
    s: &AppState,
    entry: &GlossaryEntry,
    expected_database: Option<&Path>,
    expected_entry: Option<&GlossaryEntry>,
) -> Result<(), String> {
    let _guard = try_project_operation(s)?;
    let project_guard = s.current_project.read().await;
    let project = project_guard.as_ref().ok_or("no project open")?;
    if let Some(expected) = expected_database {
        let database = project
            .database_path
            .as_deref()
            .unwrap_or(Path::new(":memory:"));
        // The reservation prevents an open from swapping the connection between
        // this identity check and the synchronous glossary write.
        if expected != database || expected != s.db.path() {
            return Err("project changed before glossary mutation; retry".into());
        }
    }
    s.glossary
        .add_entry_guarded(entry, expected_entry)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    #[test]
    fn godot_get_formats_transport_parity() {
        let state = locust_server::create_test_state();
        let list = super::format_list(&state);
        let godot = list
            .iter()
            .find(|format| format.id == "godot-dialogic")
            .unwrap();
        assert_eq!(godot.extensions, ["pck"]);
        assert_eq!(
            godot.supported_modes,
            [locust_core::models::OutputMode::Replace]
        );
        assert_eq!(
            godot.stability,
            locust_core::extraction::FormatStability::Experimental
        );
    }

    #[tokio::test]
    async fn godot_native_open_saved_file_and_inject_transport_parity() {
        use std::io::Cursor;
        let temp = tempfile::tempdir().unwrap();
        let shared = temp.path().join("shared");
        std::fs::create_dir(&shared).unwrap();
        let game = shared.join("game.pck");
        let mut header = vec![0; 100];
        header[..4].copy_from_slice(b"GDPC");
        header[4..8].copy_from_slice(&2u32.to_le_bytes());
        header[8..12].copy_from_slice(&4u32.to_le_bytes());
        let mut source = Cursor::new(header);
        let index = locust_formats::godot_pck::read_index(&mut source).unwrap();
        let mut original = Vec::new();
        locust_formats::godot_pck::rebuild(
            &mut source,
            &index,
            &[],
            &[("res://main.dtl", b"Hello\n")],
            &mut original,
        )
        .unwrap();
        std::fs::write(&game, &original).unwrap();
        std::fs::write(shared.join("index.html"), "<p>Foreign game</p>").unwrap();
        let state = locust_server::create_test_state();
        let selected = game.to_string_lossy().into_owned();
        let opened = super::apply_open_project(&state, selected.clone(), None, false)
            .await
            .unwrap();
        assert_eq!(opened.format_id, "godot-dialogic");
        assert_eq!(opened.supported_modes, [OutputMode::Replace]);
        assert!(locust_core::database::paths_identical(
            Path::new(&opened.project_path),
            &game
        ));
        let saved = super::apply_open_project_db(
            &state,
            opened.database_path,
            selected.clone(),
            "godot-dialogic".into(),
        )
        .await
        .unwrap();
        assert!(locust_core::database::paths_identical(
            Path::new(&saved.project_path),
            &game
        ));
        let mut rows = state.db.get_entries(&Default::default()).unwrap();
        rows[0].translation = Some("Hola, una traduccion mas larga".into());
        rows[0].status = StringStatus::Approved;
        state.db.save_entries(&rows).unwrap();
        for direct in [false, true] {
            let params = serde_json::from_value(serde_json::json!({
                "project_path": selected, "format_id": "godot-dialogic",
                "languages": ["es"], "direct": direct, "mode": "replace",
                "output_dir": temp.path().join("copies")
            }))
            .unwrap();
            let report = super::apply_run_inject(params, &state).await.unwrap();
            assert_eq!(report["languages_processed"], serde_json::json!(["es"]));
            let recorded = state.db.get_injection(Some("es")).unwrap().unwrap();
            assert_eq!(recorded.files.len(), 1);
            assert_eq!(recorded.files[0].rel, "game.pck");
            if direct {
                assert!(locust_core::database::paths_identical(
                    &recorded.root,
                    &shared
                ));
            } else {
                assert_eq!(std::fs::read(&game).unwrap(), original);
                assert!(!recorded.root.join("index.html").exists());
            }
        }
    }

    struct CapacitySentinel;

    impl locust_core::extraction::FormatPlugin for CapacitySentinel {
        fn id(&self) -> &str {
            "capacity-sentinel"
        }
        fn name(&self) -> &str {
            "Capacity sentinel"
        }
        fn supported_extensions(&self) -> &[&str] {
            &["bin"]
        }
        fn extract(&self, _: &Path) -> locust_core::error::Result<Vec<StringEntry>> {
            unreachable!()
        }
        fn inject(
            &self,
            path: &Path,
            _: &[StringEntry],
        ) -> locust_core::error::Result<locust_core::extraction::InjectionReport> {
            assert!(!SERVES_COMMANDS.get(), "writes a game on a runtime thread");
            let file = path.join("story.bin");
            std::fs::write(&file, b"partial output")?;
            Ok(locust_core::extraction::InjectionReport {
                files_modified: 1,
                strings_written: 1,
                strings_skipped: 1,
                files_written: vec![file],
                skip_reasons: Default::default(),
                warnings: vec![],
            })
        }
    }

    #[tokio::test]
    async fn binary_slot_fit_run_inject_transport_contract() {
        for (flag, target, direct, mode, refused) in [
            (Some(true), "oversize", false, None, true),
            (Some(true), "fit", false, None, false),
            (Some(true), "fit", false, Some("replace"), false),
            (None, "oversize", false, None, false),
            (Some(false), "oversize", false, None, false),
            (Some(true), "fit", true, None, true),
            (Some(true), "fit", false, Some("add"), true),
            (Some(false), "oversize", true, Some("add"), false),
            (None, "oversize", true, Some("add"), false),
        ] {
            let mut state = locust_server::create_test_state();
            let root = state.config_path.parent().unwrap().to_path_buf();
            let game = root.join("game");
            let output = root.join("output");
            let backups = root.join("backups");
            std::fs::create_dir(&game).unwrap();
            std::fs::write(game.join("story.bin"), b"original").unwrap();
            let mut registry = locust_core::extraction::FormatRegistry::new();
            registry.register(Box::new(CapacitySentinel));
            let mutable = Arc::get_mut(&mut state).unwrap();
            mutable.format_registry = Arc::new(registry);
            mutable.backup_manager =
                Arc::new(locust_core::backup::BackupManager::new(backups.clone()));
            pivot_project(&state).await;
            let mut row = StringEntry::new("slot", "abc", "story.bin".into());
            row.translation = Some(target.into());
            row.status = StringStatus::Translated;
            row.metadata
                .insert("binary_slot".into(), serde_json::json!("utf8"));
            state.db.save_entries(&[row]).unwrap();
            let before = pivot_snapshot(&state);
            let mut request = serde_json::json!({
                "project_path": game, "format_id": "capacity-sentinel",
                "languages": ["es"], "output_dir": output, "direct": direct
            });
            if let Some(flag) = flag {
                request["require_binary_slot_fit"] = flag.into();
            }
            if let Some(mode) = mode {
                request["mode"] = mode.into();
            }
            // run_inject delegates directly here; constructing Tauri State needs
            // the unavailable test feature (StateManager constructors are private).
            let result =
                apply_run_inject(serde_json::from_value(request.clone()).unwrap(), &state).await;
            if refused {
                let error = result.expect_err(&request.to_string());
                assert_eq!(
                    error,
                    if direct || mode == Some("add") {
                        "require_binary_slot_fit is supported only for Replace mode"
                    } else {
                        "injection error: 1 translation(s) exceed known binary slot capacity; Replace is refused before backup or output; run validation and resolve the capacity issues"
                    }
                );
                assert!(!backups.exists());
                assert!(!output.exists());
                assert!(state.db.get_injection(Some("es")).unwrap().is_none());
                assert_eq!(std::fs::read_dir(&game).unwrap().count(), 1);
            } else {
                let body = result.unwrap();
                assert!(backups.exists());
                assert!(state.db.get_injection(Some("es")).unwrap().is_some());
                if !direct {
                    assert_eq!(body["reports"]["es"]["strings_skipped"], 1);
                    assert!(output.exists());
                }
            }
            assert_eq!(pivot_snapshot(&state), before);
            assert_eq!(
                std::fs::read(game.join("story.bin")).unwrap(),
                if direct && !refused {
                    b"partial output".as_slice()
                } else {
                    b"original".as_slice()
                }
            );
        }
    }

    fn pivot_ready(id: &str) -> StringEntry {
        let mut row = StringEntry::new(id, "日本語 [name]", "script.rpy".into());
        row.translation = Some("English [name]".into());
        row.status = StringStatus::Translated;
        row
    }

    async fn pivot_project(state: &AppState) {
        *state.current_project.write().await = Some(
            serde_json::from_value(serde_json::json!({
                "path":"synthetic-game", "format_id":"renpy", "name":"Fixture"
            }))
            .unwrap(),
        );
    }

    fn pivot_snapshot(state: &AppState) -> serde_json::Value {
        serde_json::to_value(state.db.get_entries(&EntryFilter::default()).unwrap()).unwrap()
    }

    #[tokio::test]
    async fn pivot_dispatch_strict_refuses_incomplete_stale_and_invalid_controls() {
        for case in [
            "missing",
            "empty",
            "missing_file",
            "invalid_utf8",
            "blank",
            "pending",
            "error",
            "stale",
            "control",
            "physical-control",
        ] {
            let temp = tempfile::tempdir().unwrap();
            let state = locust_server::create_test_state();
            pivot_project(&state).await;
            let mut invalid = pivot_ready("z");
            let reason = match case {
                "missing" => {
                    invalid.translation = None;
                    "missing or blank translation"
                }
                "empty" => {
                    invalid.translation = Some(String::new());
                    "missing or blank translation"
                }
                "blank" => {
                    invalid.translation = Some("\t\u{a0}\u{2003}\u{3000}".into());
                    "missing or blank translation"
                }
                "pending" => {
                    invalid.status = StringStatus::Pending;
                    "not ready"
                }
                "error" => {
                    invalid.status = StringStatus::Error;
                    "not ready"
                }
                "stale" => {
                    invalid.metadata.insert(
                        locust_core::models::STALE_TRANSLATION_METADATA_KEY.into(),
                        serde_json::json!({
                            "version": 1,
                            "translated_source_sha256": "0".repeat(64),
                            "current_source_sha256": invalid.source_hash(),
                        }),
                    );
                    "stale translation"
                }
                "physical-control" => {
                    invalid.source = "English".into();
                    invalid.translation = Some("Spanish".into());
                    invalid.metadata.insert(
                        "locust_injection_source".into(),
                        serde_json::json!("日本語 [name]"),
                    );
                    "changed protected controls"
                }
                _ => {
                    invalid.translation = Some("English".into());
                    "changed protected controls"
                }
            };
            state.db.save_entries(&[pivot_ready("a"), invalid]).unwrap();
            let before = pivot_snapshot(&state);
            let error = apply_run_pivot(
                &state,
                temp.path().join("out.db").to_string_lossy().into_owned(),
                Some(true),
            )
            .await
            .expect_err(case);
            assert!(error.contains(reason), "{case}: {error}");
            assert_eq!(
                std::fs::read_dir(temp.path()).unwrap().count(),
                0,
                "no output or sidecars"
            );
            assert_eq!(pivot_snapshot(&state), before);
        }
    }

    #[tokio::test]
    async fn pivot_dispatch_complete_preserves_all_rows_and_physical_provenance() {
        let temp = tempfile::tempdir().unwrap();
        let state = locust_server::create_test_state();
        pivot_project(&state).await;
        let mut slot = pivot_ready("a");
        slot.source = "English".into();
        slot.translation = Some("Spanish".into());
        slot.metadata
            .insert("binary_slot".into(), serde_json::json!("utf8"));
        slot.metadata.insert(
            "locust_injection_source".into(),
            serde_json::json!("日本語文"),
        );
        slot.metadata.insert(
            "locust_injection_capacity".into(),
            serde_json::json!({"encoding":"utf8", "bytes":12}),
        );
        slot.context = Some("speaker".into());
        slot.tags = vec!["dialogue".into()];
        let mut reviewed = pivot_ready("b");
        reviewed.status = StringStatus::Reviewed;
        let mut approved = pivot_ready("c");
        approved.status = StringStatus::Approved;
        state.db.save_entries(&[slot, reviewed, approved]).unwrap();
        let before = pivot_snapshot(&state);
        let output = temp.path().join("complete.db");
        let result = apply_run_pivot(&state, output.to_string_lossy().into_owned(), Some(true))
            .await
            .unwrap();
        assert_eq!(result.entries, 3);
        assert_eq!(result.database_path, output.to_string_lossy());
        let pivot = locust_core::database::Database::open(&output).unwrap();
        for row in pivot.get_entries(&EntryFilter::default()).unwrap() {
            let original = state.db.get_entry(&row.id).unwrap().unwrap();
            assert_eq!(Some(row.source.as_str()), original.translation.as_deref());
            assert_eq!(
                row.injection_source().unwrap(),
                original.injection_source().unwrap()
            );
            assert_eq!(
                row.injection_capacity().unwrap(),
                original.injection_capacity().unwrap()
            );
            assert_eq!(row.status, StringStatus::Pending);
            assert!(row.translation.is_none());
            assert_eq!(row.context, original.context);
            assert_eq!(row.tags, original.tags);
        }
        assert_eq!(pivot_snapshot(&state), before);
    }

    #[tokio::test]
    async fn pivot_dispatch_legacy_absent_and_false_keep_partial_behavior() {
        for strict in [None, Some(false)] {
            let temp = tempfile::tempdir().unwrap();
            let state = locust_server::create_test_state();
            pivot_project(&state).await;
            let mut retained = pivot_ready("retained");
            retained.status = StringStatus::Pending;
            let mut blank = pivot_ready("blank");
            blank.translation = Some("  ".into());
            state
                .db
                .save_entries(&[
                    pivot_ready("ready"),
                    retained,
                    blank,
                    StringEntry::new("missing", "Source", "script.rpy".into()),
                ])
                .unwrap();
            let before = pivot_snapshot(&state);
            let result = apply_run_pivot(
                &state,
                temp.path()
                    .join("partial.db")
                    .to_string_lossy()
                    .into_owned(),
                strict,
            )
            .await
            .unwrap();
            assert_eq!(result.entries, 2);
            assert_eq!(pivot_snapshot(&state), before);
        }
    }

    #[tokio::test]
    async fn pivot_dispatch_keeps_persisted_source_bytes_and_refuses_source_as_output() {
        let temp = tempfile::tempdir().unwrap();
        let source = temp.path().join("source.db");
        let output_dir = tempfile::tempdir().unwrap();
        // Close the seed writer so its WAL is checkpointed before measuring bytes.
        let seed = locust_core::database::Database::open(&source).unwrap();
        seed.save_entries(&[
            pivot_ready("a"),
            StringEntry::new("z", "Missing", "script.rpy".into()),
        ])
        .unwrap();
        drop(seed);
        let state = locust_server::create_test_state_with_db(&source);
        pivot_project(&state).await;
        let before = std::fs::read(&source).unwrap();
        let rows_before = pivot_snapshot(&state);
        for output in [output_dir.path().join("refused.db"), source.clone()] {
            let error = apply_run_pivot(&state, output.to_string_lossy().into_owned(), Some(true))
                .await
                .unwrap_err();
            assert!(
                error.contains(if output == source {
                    "refusing to overwrite"
                } else {
                    "missing or blank translation"
                }),
                "{error}"
            );
        }
        assert_eq!(std::fs::read_dir(output_dir.path()).unwrap().count(), 0);
        assert_eq!(pivot_snapshot(&state), rows_before);
        assert_eq!(std::fs::read(&source).unwrap(), before);
        drop(state);
        assert_eq!(std::fs::read(&source).unwrap(), before);
    }

    #[tokio::test]
    async fn pivot_dispatch_preserves_admission_and_overwrite_guards() {
        let temp = tempfile::tempdir().unwrap();
        let state = locust_server::create_test_state();
        state.db.save_entries(&[pivot_ready("a")]).unwrap();
        let output = temp.path().join("out.db").to_string_lossy().into_owned();
        assert_eq!(
            apply_run_pivot(&state, output.clone(), Some(true))
                .await
                .unwrap_err(),
            "no project open"
        );
        pivot_project(&state).await;
        let guard = try_project_operation(&state).unwrap();
        assert_eq!(
            apply_run_pivot(&state, output.clone(), Some(true))
                .await
                .unwrap_err(),
            locust_server::PROJECT_BUSY_MESSAGE
        );
        drop(guard);
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 0);
        std::fs::write(&output, b"keep output").unwrap();
        assert!(apply_run_pivot(&state, output.clone(), Some(true))
            .await
            .unwrap_err()
            .contains("refusing to overwrite"));
        assert_eq!(std::fs::read(&output).unwrap(), b"keep output");
        assert_eq!(std::fs::read_dir(temp.path()).unwrap().count(), 1);
    }

    use super::*;

    #[tokio::test]
    async fn strings_manual_save_translation_and_status_records_one_final_revision() {
        let db = locust_core::database::Database::open_in_memory().unwrap();
        db.save_entries(&[StringEntry::new(
            "atomic",
            "Hello",
            PathBuf::from("story.html"),
        )])
        .unwrap();
        let saved = apply_string_patch(
            &db,
            "atomic",
            serde_json::from_value(serde_json::json!({
                "translation": "Hola", "status": "reviewed", "expected_translation": null
            }))
            .unwrap(),
        )
        .await
        .unwrap();
        assert_eq!(saved.translation.as_deref(), Some("Hola"));
        assert_eq!(saved.status, StringStatus::Reviewed);
        assert_eq!(saved.provider_used.as_deref(), Some("manual"));
        assert!(saved.translated_at.is_some());
        assert!(saved.reviewed_at.is_some());
        let history = db.get_string_history("atomic", 50).unwrap();
        assert_eq!(history.len(), 1);
        assert_eq!(history[0].old_status.as_deref(), Some("pending"));
        assert_eq!(history[0].new_status.as_deref(), Some("reviewed"));
        assert_eq!(history[0].new_translation.as_deref(), Some("Hola"));
    }

    #[tokio::test]
    async fn manual_save_conflict_preserves_row_and_maps_the_stable_message() {
        let db = locust_core::database::Database::open_in_memory().unwrap();
        let mut row = StringEntry::new("row", "Source", PathBuf::from("story.html"));
        row.translation = Some("V1".into());
        row.status = StringStatus::Approved;
        db.save_entries(&[row]).unwrap();
        for expected in [serde_json::json!("V0"), serde_json::Value::Null] {
            let data = serde_json::from_value(serde_json::json!({
                "translation": "A draft", "expected_translation": expected, "status": "pending"
            }))
            .unwrap();
            assert_eq!(
                apply_string_patch(&db, "row", data).await.unwrap_err(),
                "translation changed since it was loaded"
            );
            let saved = db.get_entry("row").unwrap().unwrap();
            assert_eq!(saved.translation.as_deref(), Some("V1"));
            assert_eq!(saved.status, StringStatus::Approved);
        }
        for body in [
            serde_json::json!({"translation":"V2", "expected_translation":"V1"}),
            serde_json::json!({"translation":"legacy"}),
            serde_json::json!({"status":"reviewed"}),
        ] {
            apply_string_patch(&db, "row", serde_json::from_value(body).unwrap())
                .await
                .unwrap();
        }
        let saved = db.get_entry("row").unwrap().unwrap();
        assert_eq!(saved.translation.as_deref(), Some("legacy"));
        assert_eq!(saved.status, StringStatus::Reviewed);
    }

    async fn assert_review_approval_conflict(edited: bool) {
        let db = locust_core::database::Database::open_in_memory().unwrap();
        let mut row = StringEntry::new("approval", "Source", PathBuf::from("story.html"));
        row.translation = Some("V1".into());
        db.save_entries(&[row]).unwrap();
        let loaded = db.get_entry("approval").unwrap().unwrap();
        db.save_translation_and_status_if_unchanged(
            "approval",
            "V2",
            "other-provider",
            Some(StringStatus::Reviewed),
            None,
        )
        .await
        .unwrap();
        let before = serde_json::to_value(db.get_entry("approval").unwrap().unwrap()).unwrap();
        let history = serde_json::to_value(db.get_string_history("approval", 50).unwrap()).unwrap();
        let mut body =
            serde_json::json!({"status":"approved", "expected_translation":loaded.translation});
        if edited {
            body["translation"] = serde_json::json!("V-review");
        }
        let error = apply_string_patch(&db, "approval", serde_json::from_value(body).unwrap())
            .await
            .unwrap_err();
        assert_eq!(error, locust_core::database::TRANSLATION_CONFLICT_MESSAGE);
        assert_eq!(
            serde_json::to_value(db.get_entry("approval").unwrap().unwrap()).unwrap(),
            before
        );
        assert_eq!(before["translation"], "V2");
        assert_eq!(before["status"], "reviewed");
        assert_eq!(
            serde_json::to_value(db.get_string_history("approval", 50).unwrap()).unwrap(),
            history
        );
    }

    #[tokio::test]
    async fn edited_review_approval_rejects_a_newer_translation() {
        assert_review_approval_conflict(true).await;
    }

    #[tokio::test]
    async fn unchanged_review_approval_rejects_a_newer_translation() {
        assert_review_approval_conflict(false).await;
    }

    #[tokio::test]
    async fn review_status_guards_match_nullable_baselines_and_preserve_attribution() {
        for translation in [None, Some(""), Some("V1")] {
            let db = locust_core::database::Database::open_in_memory().unwrap();
            let mut row = StringEntry::new("approval", "Source", PathBuf::from("story.html"));
            row.translation = translation.map(str::to_owned);
            row.provider_used = Some("original-provider".into());
            row.translated_at = Some(row.created_at);
            db.save_entries(&[row.clone()]).unwrap();
            let wrong = if translation.is_none() {
                serde_json::json!("")
            } else {
                serde_json::Value::Null
            };
            let body = serde_json::json!({"status":"approved", "expected_translation":wrong});
            assert_eq!(
                apply_string_patch(&db, "approval", serde_json::from_value(body).unwrap())
                    .await
                    .unwrap_err(),
                locust_core::database::TRANSLATION_CONFLICT_MESSAGE
            );
            let body = serde_json::json!({"status":"approved", "expected_translation":translation});
            let saved = apply_string_patch(&db, "approval", serde_json::from_value(body).unwrap())
                .await
                .unwrap();
            assert_eq!(saved.translation, row.translation);
            assert_eq!(saved.provider_used, row.provider_used);
            assert_eq!(saved.translated_at, row.translated_at);
            assert_eq!(saved.status, StringStatus::Approved);
        }
        let db = locust_core::database::Database::open_in_memory().unwrap();
        let body = serde_json::json!({"status":"approved", "expected_translation":null});
        assert_eq!(
            apply_string_patch(&db, "missing", serde_json::from_value(body).unwrap())
                .await
                .unwrap_err(),
            "entry not found"
        );
    }

    #[test]
    fn backup_response_supports_report_and_legacy_modes() {
        let state = locust_server::create_test_state();
        let root = state.config_path.parent().unwrap();
        std::fs::create_dir_all(root).unwrap();
        let manager = locust_core::backup::BackupManager::new(root.join("backups"));
        assert_eq!(
            backup_response(&manager, false).unwrap(),
            serde_json::json!([])
        );
        assert_eq!(
            backup_response(&manager, true).unwrap(),
            serde_json::json!({"entries": [], "unreadable": []})
        );
        let game = root.join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("story.txt"), b"original").unwrap();
        let healthy = manager.create_backup(&game).unwrap();
        let damaged = manager.root().join("damaged");
        std::fs::create_dir(&damaged).unwrap();
        std::fs::write(damaged.join("manifest.json"), b"{").unwrap();
        let report = backup_response(&manager, true).unwrap();
        assert_eq!(report["entries"][0]["id"], healthy.id);
        assert_eq!(report["unreadable"][0]["id"], "damaged");
        assert!(report["unreadable"][0]["error"]
            .as_str()
            .is_some_and(|e| !e.is_empty()));
        assert_eq!(backup_response(&manager, false).unwrap(), report["entries"]);
        std::fs::write(healthy.path.join("manifest.json"), b"{").unwrap();
        let all_damaged = backup_response(&manager, true).unwrap();
        assert_eq!(all_damaged["entries"], serde_json::json!([]));
        assert_eq!(all_damaged["unreadable"].as_array().unwrap().len(), 2);
        assert!(
            backup_response(&manager, false).is_err(),
            "legacy all-damaged failure stays unchanged"
        );
        let fatal_root = root.join("not-a-directory");
        std::fs::write(&fatal_root, b"file").unwrap();
        let failed = locust_core::backup::BackupManager::new(fatal_root);
        assert!(
            backup_response(&failed, true).is_err(),
            "fatal errors must not become empty reports"
        );
    }

    async fn direct_resume_fixture() -> (Arc<AppState>, PathBuf, String, String) {
        let mut state = locust_server::create_test_state();
        let root = state.config_path.parent().unwrap();
        let game = root.join("game");
        let backups = root.join("backups");
        Arc::get_mut(&mut state).unwrap().backup_manager =
            Arc::new(locust_core::backup::BackupManager::new(backups));
        std::fs::create_dir_all(&game).unwrap();
        std::fs::write(game.join("story.html"), "<p>Original source</p>").unwrap();
        let opened = apply_open_project(
            &state,
            game.to_string_lossy().into_owned(),
            Some("html-game".into()),
            false,
        )
        .await
        .unwrap();
        let mut row = state
            .db
            .get_entries(&EntryFilter::default())
            .unwrap()
            .remove(0);
        let id = row.id.clone();
        row.translation = Some("Translated".into());
        row.status = StringStatus::Approved;
        row.provider_used = Some("fixture".into());
        state.db.save_entries(&[row]).unwrap();
        locust_core::extraction::inject_direct(
            &state.format_registry,
            &state.db,
            &state.backup_manager,
            &game,
            "html-game",
            &["en".into()],
        )
        .unwrap();
        (state, game, opened.database_path, id)
    }

    #[tokio::test]
    async fn verified_resume_adapter_keeps_saved_approvals_and_zero_merge_counters() {
        let (state, game, database, id) = direct_resume_fixture().await;
        let preflight =
            project::preflight_project_open(&state.format_registry, &game, None).unwrap();
        assert_eq!(
            serde_json::to_value(preflight).unwrap()["kind"],
            "resume_available"
        );
        let result = apply_saved_project(
            &state,
            database.clone(),
            game.to_string_lossy().into_owned(),
            "html-game".into(),
            true,
        )
        .await
        .unwrap();
        assert_eq!(
            (
                result.added,
                result.updated,
                result.stale_source_reset,
                result.removed,
                result.preserved_translations
            ),
            (0, 0, 0, 0, 0)
        );
        let row = state.db.get_entry(&id).unwrap().unwrap();
        assert_eq!(row.source, "Original source");
        assert_eq!(row.translation.as_deref(), Some("Translated"));
        assert_eq!(row.status, StringStatus::Approved);
        assert_eq!(row.provider_used.as_deref(), Some("fixture"));
        assert_eq!(result.database_path, database);
        assert_eq!(
            state.current_project.read().await.as_ref().unwrap().path,
            game
        );
        assert!(state.config_path.is_file());
    }

    #[tokio::test]
    async fn verified_resume_adapter_rechecks_drift_and_admission_without_switching_project() {
        let (state, game, database, id) = direct_resume_fixture().await;
        let before_project =
            serde_json::to_value(state.current_project.read().await.clone()).unwrap();
        let before_config = serde_json::to_value(state.config.read().await.clone()).unwrap();
        let guard = try_project_operation(&state).unwrap();
        assert_eq!(
            apply_saved_project(
                &state,
                database.clone(),
                game.to_string_lossy().into_owned(),
                "html-game".into(),
                true,
            )
            .await
            .unwrap_err(),
            locust_server::PROJECT_BUSY_MESSAGE
        );
        drop(guard);
        std::fs::write(game.join("story.html"), "<p>Drift</p>").unwrap();
        assert!(apply_saved_project(
            &state,
            database.clone(),
            game.to_string_lossy().into_owned(),
            "html-game".into(),
            true,
        )
        .await
        .is_err());
        assert_eq!(state.db.path(), PathBuf::from(database));
        assert_eq!(
            state.db.get_entry(&id).unwrap().unwrap().source,
            "Original source"
        );
        assert_eq!(
            state.db.get_entry(&id).unwrap().unwrap().status,
            StringStatus::Approved
        );
        assert_eq!(
            serde_json::to_value(state.current_project.read().await.clone()).unwrap(),
            before_project
        );
        assert_eq!(
            serde_json::to_value(state.config.read().await.clone()).unwrap(),
            before_config
        );
    }

    #[test]
    fn string_facets_and_pivot_json_keep_contract_field_names() {
        let facets = serde_json::to_value(StringFacets {
            file_paths: vec!["data/Actors.json".into()],
            tags: vec!["dialogue".into()],
        })
        .unwrap();
        assert_eq!(
            facets.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["file_paths", "tags"]
        );

        let pivoted = serde_json::to_value(PivotResult {
            database_path: "/tmp/out.locust.db".into(),
            entries: 3,
        })
        .unwrap();
        assert_eq!(
            pivoted.as_object().unwrap().keys().collect::<Vec<_>>(),
            vec!["database_path", "entries"]
        );
    }

    #[test]
    fn translate_params_deserializes_fallback_provider_ids() {
        let params: TranslateParams = serde_json::from_value(serde_json::json!({
            "provider_id": "always-error",
            "fallback_provider_ids": ["mock"],
            "options": {
                "source_lang": "en",
                "target_lang": "es",
                "batch_size": 10,
                "max_concurrent": 1,
                "cost_limit_usd": null,
                "game_context": null,
                "use_glossary": false,
                "use_memory": false,
                "skip_approved": true
            }
        }))
        .unwrap();
        assert_eq!(params.provider_id, "always-error");
        assert_eq!(params.fallback_provider_ids, Some(vec!["mock".to_string()]));
    }

    #[test]
    fn provider_translation_defaults_wire_options() {
        for (provider, expected) in [
            ("google", (200, 4, Some(40_000))),
            ("antigravity", (100, 4, Some(20_000))),
            ("grok", (10, 10, Some(6000))),
            ("grok-sub", (10, 10, Some(6000))),
            ("mock", (40, 1, Some(6000))),
        ] {
            for explicit in [false, true] {
                let mut options = serde_json::json!({
                    "source_lang": "ja", "target_lang": "en",
                    "use_glossary": false, "use_memory": false, "skip_approved": true
                });
                if explicit {
                    options["batch_size"] = 7.into();
                    options["max_concurrent"] = 2.into();
                    options["max_batch_tokens"] = 900.into();
                }
                let params: TranslateParams = serde_json::from_value(
                    serde_json::json!({"provider_id": provider, "options": options}),
                )
                .unwrap();
                let resolved = params.options.resolve(&params.provider_id, None, None);
                assert_eq!(
                    (
                        resolved.batch_size,
                        resolved.max_concurrent,
                        resolved.max_batch_tokens
                    ),
                    if explicit {
                        (7, 2, Some(900))
                    } else {
                        expected
                    },
                    "{provider}"
                );
            }
        }
    }
    #[test]
    fn provider_translation_defaults_accept_omitted_command_fields() {
        let params = serde_json::from_value::<TranslateParams>(serde_json::json!({
            "provider_id": "google",
            "options": {
                "source_lang": "ja", "target_lang": "en",
                "use_glossary": true, "use_memory": true, "skip_approved": true
            }
        }));
        assert!(params.is_ok(), "{}", params.err().unwrap());
    }

    #[tokio::test]
    async fn xai_auth_poll_unknown_handle_is_clean_error() {
        let state = locust_server::create_test_state();
        let err = poll_xai_device_login(&state, "missing-handle")
            .await
            .expect_err("unknown handle must error");
        assert!(
            err.to_lowercase().contains("not found"),
            "clean error, not a panic/500: {err}"
        );
    }

    #[test]
    fn xai_auth_shapes_match_http_contract() {
        let start = serde_json::to_value(XaiAuthStartResponse {
            handle: "h1".into(),
            user_code: "ABCD".into(),
            verification_uri: "https://auth.x.ai/device".into(),
            expires_in_secs: 900,
        })
        .unwrap();
        let obj = start.as_object().unwrap();
        assert!(obj.contains_key("handle"));
        assert!(obj.contains_key("user_code"));
        assert!(obj.contains_key("verification_uri"));
        assert!(obj.contains_key("expires_in_secs"));
        assert_eq!(obj.len(), 4);

        for status in [
            locust_server::XaiAuthStatus::Pending,
            locust_server::XaiAuthStatus::Complete,
            locust_server::XaiAuthStatus::Denied,
            locust_server::XaiAuthStatus::Expired,
        ] {
            let v = serde_json::to_value(XaiAuthPollResponse { status }).unwrap();
            let s = v["status"].as_str().unwrap();
            assert!(
                matches!(s, "pending" | "complete" | "denied" | "expired"),
                "{s}"
            );
            assert_eq!(s, s.to_lowercase());
        }
    }

    #[tokio::test]
    async fn xai_auth_poll_respects_interval_without_upstream() {
        use locust_providers::xai_oauth::DeviceCode;
        use locust_server::{XaiAuthStatus, XaiPendingAuth};
        use std::sync::Arc;
        use std::time::Instant;

        let state = locust_server::create_test_state();
        *state.xai_token_url.write().await = Some("http://127.0.0.1:1/oauth2/token".into());
        let handle = "interval-handle".to_string();
        state.xai_pending.insert(
            handle.clone(),
            XaiPendingAuth {
                device: Arc::new(DeviceCode::from_parts(
                    "raw-device-must-not-leak",
                    "CODE",
                    "https://auth.x.ai/device",
                    60,
                    900,
                    u64::MAX,
                )),
                last_poll: Some(Instant::now()),
            },
        );
        let resp = poll_xai_device_login(&state, &handle).await.unwrap();
        assert_eq!(resp.status, XaiAuthStatus::Pending);
    }

    fn write_tauri_locust_db(rows: &[StringEntry]) -> (tempfile::TempDir, PathBuf) {
        let path_guard = tempfile::Builder::new()
            .prefix("locust_opendb_tauri_")
            .tempdir()
            .unwrap();
        let path = path_guard.path().join("fixture.locust.db");
        let db = locust_core::database::Database::open(&path).unwrap();
        db.save_entries(rows).unwrap();
        drop(db);
        (path_guard, path)
    }

    fn translated_entry(id: &str, source: &str, translation: &str) -> StringEntry {
        let mut e = StringEntry::new(id, source, PathBuf::from("data/a.json"));
        e.translation = Some(translation.into());
        e.status = StringStatus::Translated;
        e
    }

    thread_local! {
        static SERVES_COMMANDS: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    }

    // `#[tokio::test]` has one thread, so work that holds it lets nothing else run.
    #[tokio::test]
    async fn copying_a_game_and_a_pivot_leave_the_runtime_free() {
        let mut state = locust_server::create_test_state();
        let root = state.config_path.parent().unwrap().to_path_buf();
        let game = root.join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("story.bin"), b"original").unwrap();
        let mut registry = locust_core::extraction::FormatRegistry::new();
        registry.register(Box::new(CapacitySentinel));
        let mutable = Arc::get_mut(&mut state).unwrap();
        mutable.format_registry = Arc::new(registry);
        let backups = locust_core::backup::BackupManager::new(root.join("backups"));
        mutable.backup_manager = Arc::new(backups);
        pivot_project(&state).await;
        let mut row = StringEntry::new("slot", "abc", "story.bin".into());
        row.translation = Some("fit".into());
        row.status = StringStatus::Translated;
        state.db.save_entries(&[row]).unwrap();
        let request = serde_json::from_value(serde_json::json!({
            "project_path": game, "format_id": "capacity-sentinel",
            "languages": ["es"], "output_dir": root.join("copies"),
        }))
        .unwrap();
        SERVES_COMMANDS.set(true);
        apply_run_inject(request, &state).await.unwrap();
        SERVES_COMMANDS.set(false);
        let output = root.join("pivot.locust.db").to_string_lossy().into_owned();
        let other = tokio::spawn(async {});
        apply_run_pivot(&state, output, None).await.unwrap();
        assert!(other.is_finished(), "pivot");
    }

    #[tokio::test]
    async fn validation_requires_an_open_project() {
        let state = locust_server::create_test_state();
        state
            .db
            .save_entries(&[translated_entry("leftover", "Hello", "Hola")])
            .unwrap();
        let before = serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap();
        let issues_before =
            serde_json::to_value(state.db.get_validation_issues(None).unwrap()).unwrap();

        assert_eq!(
            apply_run_validation(&state).await.unwrap_err(),
            "no project open"
        );
        assert_eq!(
            serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(state.db.get_validation_issues(None).unwrap()).unwrap(),
            issues_before
        );
    }

    #[tokio::test]
    async fn export_requires_an_open_project() {
        let state = locust_server::create_test_state();
        state
            .db
            .save_entries(&[translated_entry("leftover", "Hello", "Hola")])
            .unwrap();
        let before = serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap();
        let output = std::env::temp_dir().join(format!("locust_export_{}", uuid::Uuid::new_v4()));

        for format in ["po", "xliff", "tmx"] {
            let file = output.with_extension(format);
            assert_eq!(
                apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    file.to_string_lossy().into_owned(),
                    None,
                    None,
                    Some("ja".into()),
                    None,
                )
                .await
                .unwrap_err(),
                "no project open"
            );
            assert!(!file.exists());
        }
        assert_eq!(
            serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap(),
            before
        );
    }

    #[tokio::test]
    async fn export_preserves_database_and_sidecars() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_export_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let project = dir.join("project.locust.db");
        let state = locust_server::create_test_state_with_db(&project);
        *state.current_project.write().await = Some(ProjectInfo::default());
        state
            .db
            .save_entries(&[translated_entry("hello", "Hello", "Hola")])
            .unwrap();
        let before_rows =
            serde_json::to_value(state.db.get_entries(&EntryFilter::default()).unwrap()).unwrap();
        let before_bytes = std::fs::read(&project).unwrap();

        for format in ["po", "xliff", "tmx"] {
            for suffix in ["", "-wal", "-shm", "-journal"] {
                let output = dir.join(format!("project.locust.db{suffix}"));
                let before_output = output.exists().then(|| std::fs::read(&output).unwrap());
                let err = apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    None,
                    None,
                    Some("ja".into()),
                    None,
                )
                .await
                .unwrap_err();
                assert!(err.contains("choose a different file"), "{err}");
                assert_eq!(std::fs::read(&project).unwrap(), before_bytes);
                assert_eq!(
                    output.exists().then(|| std::fs::read(&output).unwrap()),
                    before_output
                );
            }
        }
        drop(state);
        let reopened = locust_core::database::Database::open(&project).unwrap();
        assert_eq!(
            serde_json::to_value(reopened.get_entries(&EntryFilter::default()).unwrap()).unwrap(),
            before_rows
        );
        drop(reopened);
        std::fs::remove_file(&project).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[tokio::test]
    async fn export_xliff_names_the_source_language_that_the_user_chose() {
        let dir = tempfile::tempdir().unwrap();
        let state = locust_server::create_test_state_with_db(&dir.path().join("project.locust.db"));
        *state.current_project.write().await = Some(ProjectInfo::default());
        state.config.write().await.default_source_lang = "auto".into();
        state
            .db
            .save_entries(&[translated_entry("hello", "Hello", "Hola")])
            .unwrap();
        for (chosen, source) in [(None, "auto"), (Some("en"), "en")] {
            let output = dir.path().join(format!("{source}.xliff"));
            apply_export_translations(
                &state,
                "xliff".into(),
                "es".into(),
                output.to_string_lossy().into_owned(),
                None,
                None,
                chosen.map(str::to_string),
                None,
            )
            .await
            .unwrap();
            let catalog = std::fs::read_to_string(&output).unwrap();
            assert!(
                catalog.contains(&format!("source-language=\"{source}\"")),
                "{catalog}"
            );
        }
    }

    #[tokio::test]
    async fn export_allows_confirmed_catalog_replacement() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_export_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let project = dir.join("project.locust.db");
        let state = locust_server::create_test_state_with_db(&project);
        *state.current_project.write().await = Some(ProjectInfo::default());
        state
            .db
            .save_entries(&[translated_entry("hello", "Hello", "Hola")])
            .unwrap();
        let output = dir.join("catalog.po");
        std::fs::write(&output, b"previous catalog").unwrap();

        let result = apply_export_translations(
            &state,
            "po".into(),
            "es".into(),
            output.to_string_lossy().into_owned(),
            None,
            None,
            Some("ja".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result["entries"], 1);
        let content = std::fs::read_to_string(&output).unwrap();
        let entries = locust_core::export::import_po(&content).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].translation, "Hola");
        drop(state);
        std::fs::remove_file(&output).unwrap();
        std::fs::remove_file(&project).unwrap();
        std::fs::remove_dir(&dir).unwrap();
    }

    #[cfg(windows)]
    #[tokio::test]
    async fn export_locked_destination_preserves_catalog_and_cleans_staging() {
        use std::os::windows::fs::OpenOptionsExt;

        let (dir, state) = export_scope_state().await;
        let catalogs = dir.path().join("exports_日本語");
        std::fs::create_dir(&catalogs).unwrap();
        for format in ["po", "xliff", "tmx"] {
            let output = catalogs.join(format!("traducción_日本語.{format}"));
            let sentinel = b"translator edits\0\xff\n";
            std::fs::write(&output, sentinel).unwrap();
            let held = std::fs::OpenOptions::new()
                .read(true)
                .share_mode(3)
                .open(&output)
                .unwrap();
            let error = apply_export_translations(
                &state,
                format.into(),
                "es".into(),
                output.to_string_lossy().into_owned(),
                None,
                None,
                Some("ja".into()),
                None,
            )
            .await
            .unwrap_err();
            assert!(
                error.contains("close any application using the destination and retry"),
                "{error}"
            );
            assert_eq!(std::fs::read(&output).unwrap(), sentinel);
            drop(held);
            assert_eq!(std::fs::read_dir(&catalogs).unwrap().count(), 1);
            std::fs::remove_file(&output).unwrap();
            assert!(try_project_operation(&state).is_ok());
        }
    }

    async fn export_scope_state() -> (tempfile::TempDir, Arc<AppState>) {
        let dir = tempfile::tempdir().unwrap();
        let state = locust_server::create_test_state_with_db(&dir.path().join("project.db"));
        *state.current_project.write().await = Some(ProjectInfo::default());
        state.config.write().await.default_source_lang = "ja".into();
        let rows = [
            ("z", "story/a.rpy", StringStatus::Translated),
            ("b", "story/a.rpy", StringStatus::Reviewed),
            ("a", "story/a.rpy", StringStatus::Pending),
            ("c", "story/a.rpy", StringStatus::Approved),
            ("d", "story/a.rpy", StringStatus::Error),
            ("e", "story/b.rpy", StringStatus::Translated),
        ]
        .into_iter()
        .map(|(id, file, status)| {
            let mut row = translated_entry(id, &format!("Source {id}"), &format!("Destino {id}"));
            row.file_path = file.into();
            row.status = status;
            row
        })
        .collect::<Vec<_>>();
        state.db.save_entries(&rows).unwrap();
        (dir, state)
    }

    // Exercise the real HTTP route alongside the native command without a
    // second HTTP client dependency. Test queries contain only ASCII URL bytes.
    async fn http_export(base: &str, format: &str, query: &str) -> (u16, Vec<u8>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let address = base.strip_prefix("http://").unwrap();
        let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
        let source = if format == "tmx" {
            "&source_lang=ja"
        } else {
            ""
        };
        connection.write_all(format!("GET /api/export/{format}?lang=es{source}{query} HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n").as_bytes()).await.unwrap();
        let mut response = Vec::new();
        connection.read_to_end(&mut response).await.unwrap();
        let split = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, response[split + 4..].to_vec())
    }

    #[tokio::test]
    async fn export_rejects_stale_project_identity_without_touching_destinations() {
        let (dir, state) = export_scope_state().await;
        let a = state.db.path();
        let b = dir.path().join("B project.db");
        locust_core::database::Database::open(&b)
            .unwrap()
            .save_entries(&[translated_entry("b", "Project B", "Proyecto B")])
            .unwrap();
        {
            let _opening = try_project_operation(&state).unwrap();
            state.db.reopen(&b).unwrap();
            state
                .current_project
                .write()
                .await
                .as_mut()
                .unwrap()
                .database_path = Some(b);
        }
        for format in ["po", "xliff", "tmx"] {
            for existing in [false, true] {
                let output = dir.path().join(if existing {
                    "existing.catalog"
                } else {
                    "new.catalog"
                });
                if existing {
                    std::fs::write(&output, b"keep this catalog").unwrap();
                }
                let error = apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    None,
                    None,
                    Some("ja".into()),
                    Some(a.clone()),
                )
                .await
                .unwrap_err();
                assert_eq!(error, "project changed before export; retry");
                if existing {
                    assert_eq!(std::fs::read(&output).unwrap(), b"keep this catalog");
                } else {
                    assert!(!output.exists());
                }
                assert!(try_project_operation(&state).is_ok());
            }
        }
    }

    #[tokio::test]
    async fn export_identity_checks_both_project_metadata_and_live_database() {
        let (dir, state) = export_scope_state().await;
        let a = state.db.path();
        state
            .current_project
            .write()
            .await
            .as_mut()
            .unwrap()
            .database_path = Some(a.clone());
        let b = dir.path().join("B project.db");
        locust_core::database::Database::open(&b)
            .unwrap()
            .save_entries(&[translated_entry("b", "Project B", "Proyecto B")])
            .unwrap();
        state.db.reopen(&b).unwrap();
        for expected in [&a, &b] {
            for format in ["po", "xliff", "tmx"] {
                let output = dir.path().join("new.catalog");
                let error = apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    None,
                    None,
                    Some("ja".into()),
                    Some(expected.clone()),
                )
                .await
                .unwrap_err();
                assert_eq!(error, "project changed before export; retry");
                assert!(!output.exists());
            }
        }
    }

    #[tokio::test]
    async fn export_matching_identity_and_legacy_keep_exact_bytes() {
        let (dir, state) = export_scope_state().await;
        let database = state.db.path();
        state
            .current_project
            .write()
            .await
            .as_mut()
            .unwrap()
            .database_path = Some(database.clone());
        let entries = state.db.get_entries(&EntryFilter::default()).unwrap();
        for format in ["po", "xliff", "tmx"] {
            let bytes = match format {
                "po" => locust_core::export::export_po(&entries, "ja", "es"),
                "xliff" => locust_core::export::export_xliff(&entries, "ja", "es"),
                "tmx" => locust_core::export::export_tmx(&entries, "ja", "es").unwrap(),
                _ => unreachable!(),
            };
            for expected in [Some(database.clone()), None] {
                let output = dir.path().join(format!("catalog.{format}"));
                std::fs::write(&output, b"previous catalog").unwrap();
                let result = apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    None,
                    None,
                    Some("ja".into()),
                    expected,
                )
                .await
                .unwrap();
                assert_eq!(std::fs::read(&output).unwrap(), bytes.as_bytes());
                assert_eq!(result["entries"], entries.len());
                assert_eq!(result["bytes"], bytes.len());
                assert!(try_project_operation(&state).is_ok());
            }
        }
    }

    #[tokio::test]
    async fn export_identity_respects_project_reservation_and_memory_fallback() {
        let dir = tempfile::tempdir().unwrap();
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo::default());
        state
            .db
            .save_entries(&[translated_entry("a", "Hello", "Hola")])
            .unwrap();
        let memory = PathBuf::from(":memory:");
        let held = try_project_operation(&state).unwrap();
        let output = dir.path().join("absent/catalog");
        for expected in [Some(memory.clone()), None] {
            for format in ["po", "xliff", "tmx"] {
                let error = apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    None,
                    None,
                    Some("ja".into()),
                    expected.clone(),
                )
                .await
                .unwrap_err();
                assert_eq!(error, locust_server::PROJECT_BUSY_MESSAGE);
                assert!(!output.parent().unwrap().exists());
            }
        }
        drop(held);
        // The existing destination guard cannot canonicalize an in-memory DB.
        // A matching memory identity must reach the same legacy refusal.
        for format in ["po", "xliff", "tmx"] {
            let legacy = apply_export_translations(
                &state,
                format.into(),
                "es".into(),
                output.to_string_lossy().into_owned(),
                None,
                None,
                Some("ja".into()),
                None,
            )
            .await
            .unwrap_err();
            let guarded = apply_export_translations(
                &state,
                format.into(),
                "es".into(),
                output.to_string_lossy().into_owned(),
                None,
                None,
                Some("ja".into()),
                Some(memory.clone()),
            )
            .await
            .unwrap_err();
            assert!(legacy.starts_with("IO error:"), "{legacy}");
            assert_eq!(guarded, legacy);
            assert!(!output.parent().unwrap().exists());
        }
    }

    #[tokio::test]
    async fn export_scopes_match_http_bytes_order_and_legacy_unfiltered_output() {
        let (dir, state) = export_scope_state().await;
        let all = state.db.get_entries(&EntryFilter::default()).unwrap();
        let (base, server) = locust_server::start_test_server(state.clone()).await;
        for (file, statuses, query, ids) in [
            (None, None, "", vec!["a", "b", "c", "d", "e", "z"]),
            (
                Some("story/a.rpy"),
                None,
                "&file=story/a.rpy",
                vec!["a", "b", "c", "d", "z"],
            ),
            (
                None,
                Some(vec!["translated", "reviewed", "translated"]),
                "&status=translated&status=reviewed&status=translated",
                vec!["b", "e", "z"],
            ),
            (
                Some("story/a.rpy"),
                Some(vec!["translated", "reviewed"]),
                "&file=story/a.rpy&status=translated&status=reviewed",
                vec!["b", "z"],
            ),
            (
                None,
                Some(vec![
                    "pending",
                    "translated",
                    "reviewed",
                    "approved",
                    "error",
                ]),
                "&status=pending&status=translated&status=reviewed&status=approved&status=error",
                vec!["a", "b", "c", "d", "e", "z"],
            ),
        ] {
            let expected: Vec<_> = all
                .iter()
                .filter(|row| ids.contains(&row.id.as_str()))
                .cloned()
                .collect();
            for format in ["po", "xliff", "tmx"] {
                let output = dir.path().join(format!("assignment.{format}"));
                let result = apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    file.map(str::to_owned),
                    statuses
                        .as_ref()
                        .map(|values| values.iter().map(|value| (*value).into()).collect()),
                    Some("ja".into()),
                    None,
                )
                .await
                .unwrap();
                assert_eq!(result["entries"], expected.len());
                let bytes = std::fs::read(&output).unwrap();
                let legacy = match format {
                    "po" => locust_core::export::export_po(&expected, "ja", "es"),
                    "xliff" => locust_core::export::export_xliff(&expected, "ja", "es"),
                    "tmx" => locust_core::export::export_tmx(&expected, "ja", "es").unwrap(),
                    _ => unreachable!(),
                };
                assert_eq!(bytes, legacy.as_bytes());
                assert_eq!(result["bytes"], bytes.len());
                let (status, http_bytes) = http_export(&base, format, query).await;
                assert_eq!(status, 200);
                assert_eq!(http_bytes, bytes, "{format}: {query}");
            }
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn export_scope_errors_match_http_and_never_create_or_replace_a_file() {
        let (dir, state) = export_scope_state().await;
        let (base, server) = locust_server::start_test_server(state.clone()).await;
        for (file, statuses, query, error) in [
            (Some("missing.rpy"), None, "&file=missing.rpy", "no entries to export"),
            (Some("story/A.rpy"), None, "&file=story/A.rpy", "no entries to export"),
            (Some("story/b.rpy"), Some(vec!["reviewed"]), "&file=story/b.rpy&status=reviewed", "no entries to export"),
            (None, Some(vec![]), "&status=", "no entries to export"),
            (None, Some(vec!["bogus"]), "&status=bogus", "invalid export status 'bogus'; valid values: pending, translated, reviewed, approved, error"),
        ] {
            for format in ["po", "xliff", "tmx"] {
                for existing in [false, true] {
                    let output = dir.path().join(if existing { "existing.po" } else { "absent/assignment.po" });
                    if existing { std::fs::write(&output, b"keep this catalog").unwrap(); }
                    let result = apply_export_translations(&state, format.into(), "es".into(), output.to_string_lossy().into_owned(), file.map(str::to_owned), statuses.as_ref().map(|values| values.iter().map(|value| (*value).into()).collect()),
                    Some("ja".into()),
                    None,
                ).await;
                    assert_eq!(result.unwrap_err(), error);
                    if existing {
                        assert_eq!(std::fs::read(&output).unwrap(), b"keep this catalog");
                    } else {
                        assert!(!output.parent().unwrap().exists());
                    }
                }
                let (status, body) = http_export(&base, format, query).await;
                assert_eq!(status, 400);
                assert_eq!(body, error.as_bytes());
            }
        }
        let held = try_project_operation(&state).unwrap();
        let output = dir.path().join("blocked.po");
        for format in ["po", "xliff", "tmx"] {
            assert_eq!(
                apply_export_translations(
                    &state,
                    format.into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    Some("story/a.rpy".into()),
                    Some(vec!["translated".into()]),
                    Some("ja".into()),
                    None,
                )
                .await
                .unwrap_err(),
                locust_server::PROJECT_BUSY_MESSAGE
            );
            assert!(!output.exists());
        }
        drop(held);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn tmx_scoped_native_export_round_trips_through_preview_and_apply() {
        use locust_core::models::STALE_TRANSLATION_METADATA_KEY;
        let (dir, state) = export_scope_state().await;
        let exact = " \t日本語 & <same>\r\n\\V[7] e\u{301}  ";
        let mut stale = state.db.get_entry("b").unwrap().unwrap();
        stale.metadata.insert(
            STALE_TRANSLATION_METADATA_KEY.into(),
            serde_json::json!(false),
        );
        let mut first = state.db.get_entry("z").unwrap().unwrap();
        first.source = exact.into();
        first.translation = Some(" ¡Hola!\r\n<&> ".into());
        let mut duplicate = translated_entry("id:\t日本語\r\n\"|", exact, "Otro destino");
        duplicate.file_path = "story/a.rpy".into();
        state
            .db
            .save_entries(&[stale.clone(), first.clone(), duplicate.clone()])
            .unwrap();
        let output = dir.path().join("assignment.tmx");
        let path = output.to_string_lossy().into_owned();
        std::fs::write(&output, "previous catalog").unwrap();
        let result = apply_export_translations(
            &state,
            "tmx".into(),
            "es-MX".into(),
            path.clone(),
            Some("story/a.rpy".into()),
            Some(vec![
                "reviewed".into(),
                "translated".into(),
                "reviewed".into(),
            ]),
            Some("en-US".into()),
            None,
        )
        .await
        .unwrap();
        let content = std::fs::read_to_string(&output).unwrap();
        assert_eq!(result["entries"], 3);
        assert_eq!(result["bytes"], content.len());
        let units = locust_core::export::import_tmx(&content, "en-US", "es-MX").unwrap();
        assert_eq!(units.len(), 3);
        assert!(content.contains("srclang=\"en-US\""));
        assert!(content.contains("xml:lang=\"es-MX\""));
        assert!(locust_core::export::import_tmx(&content, "en", "es-MX").is_err());
        for row in [&stale, &first, &duplicate] {
            let unit = units.iter().find(|unit| unit.id == row.id).unwrap();
            assert_eq!(unit.source, row.source);
            assert_eq!(unit.target, row.translation.as_deref().unwrap());
            assert_eq!(unit.needs_review, row.id == stale.id);
        }
        let originals = [first, duplicate];
        for row in &originals {
            let mut empty = row.clone();
            empty.translation = None;
            empty.status = StringStatus::Pending;
            state.db.save_entries(&[empty]).unwrap();
        }
        let before =
            serde_json::to_value(state.db.get_entries(&EntryFilter::default()).unwrap()).unwrap();
        state.config.write().await.default_source_lang = "en-US".into();
        state.config.write().await.default_target_lang = "es-MX".into();
        let preview = preview_import_file(&state, "tmx".into(), path.clone(), true)
            .await
            .unwrap();
        assert_eq!(preview["fill"], 2);
        assert_eq!(preview["skipped"], 1);
        assert_eq!(
            serde_json::to_value(state.db.get_entries(&EntryFilter::default()).unwrap()).unwrap(),
            before
        );
        let report = apply_import_file_preview(
            &state,
            "tmx".into(),
            path,
            true,
            preview["plan_token"].as_str().unwrap().into(),
            false,
        )
        .await
        .unwrap();
        assert_eq!(report["imported"], 2);
        assert_eq!(report["skipped"], 1);
        for row in originals {
            let saved = state.db.get_entry(&row.id).unwrap().unwrap();
            assert_eq!(saved.source, row.source);
            assert_eq!(saved.translation, row.translation);
            assert_eq!(saved.status, StringStatus::Translated);
            assert_eq!(saved.provider_used.as_deref(), Some("import"));
        }
        assert_eq!(
            serde_json::to_value(state.db.get_entry(&stale.id).unwrap().unwrap()).unwrap(),
            serde_json::to_value(stale).unwrap()
        );
    }

    #[tokio::test]
    async fn tmx_codec_refusals_match_http_without_touching_destinations() {
        let (dir, state) = export_scope_state().await;
        let (base, server) = locust_server::start_test_server(state.clone()).await;
        for (source, target, expected) in [
            (
                "illegal \u{1} XML".into(),
                "target".into(),
                "illegal XML 1.0 character",
            ),
            (
                "x".repeat(1024 * 1024 + 1),
                "target".into(),
                "decoded field exceeds byte limit",
            ),
            (
                "source".into(),
                "x".repeat(1024 * 1024 + 1),
                "decoded field exceeds byte limit",
            ),
        ] {
            let mut row = translated_entry("refusal", &source, &target);
            row.file_path = "refusal.rpy".into();
            state.db.save_entries(&[row]).unwrap();
            let (status, http_error) = http_export(&base, "tmx", "&file=refusal.rpy").await;
            assert_eq!(status, 400);
            for existing in [false, true] {
                let output = dir.path().join(if existing {
                    "existing.tmx"
                } else {
                    "absent/catalog.tmx"
                });
                if existing {
                    std::fs::write(&output, b"keep this catalog").unwrap();
                }
                let error = apply_export_translations(
                    &state,
                    "tmx".into(),
                    "es".into(),
                    output.to_string_lossy().into_owned(),
                    Some("refusal.rpy".into()),
                    None,
                    Some("ja".into()),
                    None,
                )
                .await
                .unwrap_err();
                assert!(error.contains(expected), "{error}");
                assert_eq!(error.as_bytes(), http_error);
                if existing {
                    assert_eq!(std::fs::read(output).unwrap(), b"keep this catalog");
                } else {
                    assert!(!output.parent().unwrap().exists());
                }
            }
        }
        // Field limits hold individually; escaping makes the complete document too large.
        let rows: Vec<_> = (0..7)
            .map(|id| {
                StringEntry::new(
                    format!("large-{id}"),
                    "&".repeat(1024 * 1024),
                    "large.rpy".into(),
                )
            })
            .collect();
        state.db.save_entries(&rows).unwrap();
        let output = dir.path().join("existing.tmx");
        let error = apply_export_translations(
            &state,
            "tmx".into(),
            "es".into(),
            output.to_string_lossy().into_owned(),
            Some("large.rpy".into()),
            None,
            Some("ja".into()),
            None,
        )
        .await
        .unwrap_err();
        assert!(error.contains("document exceeds 32 MiB"), "{error}");
        assert_eq!(std::fs::read(&output).unwrap(), b"keep this catalog");
        let (status, body) = http_export(&base, "tmx", "&file=large.rpy").await;
        assert_eq!(status, 400);
        assert_eq!(body, error.as_bytes());
        for source in [None, Some(""), Some("und"), Some("ES")] {
            let error = apply_export_translations(
                &state,
                "tmx".into(),
                "es".into(),
                output.to_string_lossy().into_owned(),
                Some("story/a.rpy".into()),
                None,
                source.map(str::to_owned),
                None,
            )
            .await
            .unwrap_err();
            assert!(
                error.contains(if source.is_none() {
                    "missing field `source_lang`"
                } else if source == Some("ES") {
                    "languages must differ"
                } else {
                    "concrete ASCII language tag"
                }),
                "{error}"
            );
            assert_eq!(std::fs::read(&output).unwrap(), b"keep this catalog");
        }
        // Invalid rows outside a valid file/status scope cannot poison that export.
        let result = apply_export_translations(
            &state,
            "tmx".into(),
            "es".into(),
            output.to_string_lossy().into_owned(),
            Some("story/a.rpy".into()),
            Some(vec!["reviewed".into()]),
            Some("ja".into()),
            None,
        )
        .await
        .unwrap();
        assert_eq!(result["entries"], 1);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn import_requires_an_open_project() {
        let state = locust_server::create_test_state();
        state
            .db
            .save_entries(&[translated_entry("leftover", "Hello", "Hola")])
            .unwrap();
        let before = serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap();
        let input_guard = tempfile::Builder::new()
            .prefix("locust_import_")
            .tempdir()
            .unwrap();
        let input = input_guard.path().join("catalog");
        let po = "msgctxt \"leftover\"\nmsgid \"Hello\"\nmsgstr \"Wrong\"\n";
        let xliff = r#"<xliff version="1.2"><file><body><trans-unit id="leftover"><source>Hello</source><target>Wrong</target></trans-unit></body></file></xliff>"#;

        for (format, body) in [("po", po), ("xliff", xliff)] {
            std::fs::write(&input, body).unwrap();
            assert_eq!(
                apply_import_translations(
                    &state,
                    format.into(),
                    input.to_string_lossy().into_owned(),
                    false,
                )
                .await
                .unwrap_err(),
                "no project open"
            );
            assert_eq!(
                serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap(),
                before
            );
        }
        std::fs::remove_file(&input).unwrap();
    }

    async fn import_preview_fixture() -> (tempfile::TempDir, Arc<AppState>) {
        let directory = tempfile::tempdir().unwrap();
        let state = locust_server::create_test_state_with_db(&directory.path().join("project.db"));
        *state.current_project.write().await = Some(ProjectInfo::default());
        state.config.write().await.default_source_lang = "en".into();
        state.config.write().await.default_target_lang = "es".into();
        let mut reviewed = translated_entry("replace", "Replace", "Reviewed local text");
        reviewed.status = StringStatus::Reviewed;
        let mut identical = translated_entry("same", "Same", "Identical");
        identical.status = StringStatus::Approved;
        state
            .db
            .save_entries(&[
                StringEntry::new("fill", "Fill", "story/a.rpy".into()),
                reviewed,
                identical,
                translated_entry("stale", "Current source", "Keep stale source"),
            ])
            .unwrap();
        (directory, state)
    }

    fn import_preview_catalog(format: &str) -> String {
        let entries = [
            translated_entry("fill", "Fill", "Filled"),
            translated_entry("replace", "Replace", "Reviewer text"),
            translated_entry("same", "Same", "Identical"),
            translated_entry("stale", "Old source", "Wrong"),
            translated_entry("unknown", "Unknown", "Unknown text"),
        ];
        match format {
            "po" => locust_core::export::export_po(&entries, "en", "es"),
            "xliff" => locust_core::export::export_xliff(&entries, "en", "es"),
            "tmx" => locust_core::export::export_tmx(&entries, "en", "es").unwrap(),
            _ => unreachable!(),
        }
    }

    fn import_preview_rows(state: &AppState) -> serde_json::Value {
        serde_json::to_value(state.db.get_entries(&EntryFilter::default()).unwrap()).unwrap()
    }

    async fn http_import_preview(
        base: &str,
        format: &str,
        operation: &str,
        body: &serde_json::Value,
    ) -> (u16, Vec<u8>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let address = base.strip_prefix("http://").unwrap();
        let body = serde_json::to_vec(body).unwrap();
        let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
        let headers = format!("POST /api/import/{format}/{operation} HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        connection.write_all(headers.as_bytes()).await.unwrap();
        connection.write_all(&body).await.unwrap();
        let mut response = Vec::new();
        connection.read_to_end(&mut response).await.unwrap();
        let split = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let headers = std::str::from_utf8(&response[..split]).unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        (status, response[split + 4..].to_vec())
    }

    #[tokio::test]
    async fn import_preview_native_matches_http_and_never_writes() {
        let (directory, state) = import_preview_fixture().await;
        let (base, server) = locust_server::start_test_server(state.clone()).await;
        let before = import_preview_rows(&state);
        for format in ["po", "xliff", "tmx"] {
            let content = import_preview_catalog(format);
            let input = directory.path().join(format!("catalog.{format}"));
            std::fs::write(&input, &content).unwrap();
            for keep_existing in [true, false] {
                let native = preview_import_file(
                    &state,
                    format.into(),
                    input.to_string_lossy().into_owned(),
                    keep_existing,
                )
                .await
                .unwrap();
                let (status, body) = http_import_preview(
                    &base,
                    format,
                    "preview",
                    &serde_json::json!({
                        "content": content, "keep_existing": keep_existing,
                    }),
                )
                .await;
                assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
                let http: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(native, http, "{format}, keep_existing={keep_existing}");
                assert_eq!(native["fill"], 1);
                assert_eq!(native["replace"], if keep_existing { 0 } else { 1 });
                assert_eq!(native["kept_existing"], if keep_existing { 1 } else { 0 });
                assert_eq!(native["unchanged"], 1);
                assert_eq!(native["unknown_ids"], 1);
                assert_eq!(native["stale_sources"], 1);
                if !keep_existing {
                    assert_eq!(native["replacements"][0]["id"], "replace");
                    assert_eq!(native["replacements"][0]["previous_status"], "reviewed");
                    assert_eq!(
                        native["replacements"][0]["previous_text"],
                        "Reviewed local text"
                    );
                    assert_eq!(native["replacements"][0]["new_text"], "Reviewer text");
                }
                assert_eq!(import_preview_rows(&state), before);
            }
        }
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn import_preview_apply_native_matches_http_for_all_catalogs() {
        for format in ["po", "xliff", "tmx"] {
            for keep_existing in [true, false] {
                let (directory, native_state) = import_preview_fixture().await;
                let (_http_directory, http_state) = import_preview_fixture().await;
                let (base, server) = locust_server::start_test_server(http_state.clone()).await;
                let content = import_preview_catalog(format);
                let input = directory.path().join(format!("catalog.{format}"));
                std::fs::write(&input, &content).unwrap();
                let preview = preview_import_file(
                    &native_state,
                    format.into(),
                    input.to_string_lossy().into_owned(),
                    keep_existing,
                )
                .await
                .unwrap();
                let (status, body) = http_import_preview(
                    &base,
                    format,
                    "preview",
                    &serde_json::json!({
                        "content": content, "keep_existing": keep_existing,
                    }),
                )
                .await;
                assert_eq!(status, 200);
                let http_preview: serde_json::Value = serde_json::from_slice(&body).unwrap();
                let native = apply_import_file_preview(
                    &native_state,
                    format.into(),
                    input.to_string_lossy().into_owned(),
                    keep_existing,
                    preview["plan_token"].as_str().unwrap().into(),
                    false,
                )
                .await
                .unwrap();
                let (status, body) = http_import_preview(
                    &base,
                    format,
                    "apply",
                    &serde_json::json!({
                        "content": content, "keep_existing": keep_existing,
                        "plan_token": http_preview["plan_token"],
                    }),
                )
                .await;
                assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
                let http: serde_json::Value = serde_json::from_slice(&body).unwrap();
                assert_eq!(native, http, "{format}, keep_existing={keep_existing}");
                for id in ["fill", "replace", "same", "stale"] {
                    let native = native_state.db.get_entry(id).unwrap().unwrap();
                    let http = http_state.db.get_entry(id).unwrap().unwrap();
                    assert_eq!(native.translation, http.translation);
                    assert_eq!(native.status, http.status);
                }
                assert_eq!(
                    native_state
                        .db
                        .get_entry("fill")
                        .unwrap()
                        .unwrap()
                        .translation
                        .as_deref(),
                    Some("Filled")
                );
                assert_eq!(
                    native_state
                        .db
                        .get_entry("replace")
                        .unwrap()
                        .unwrap()
                        .translation
                        .as_deref(),
                    Some(if keep_existing {
                        "Reviewed local text"
                    } else {
                        "Reviewer text"
                    })
                );
                assert_eq!(
                    native_state.db.get_entry("same").unwrap().unwrap().status,
                    StringStatus::Approved
                );
                server.abort();
                let _ = server.await;
            }
        }
    }

    #[tokio::test]
    async fn import_language_refusals_warnings_and_confirmation_match_http() {
        for format in ["po", "xliff", "tmx"] {
            let (directory, native_state) = import_preview_fixture().await;
            let (_http_directory, http_state) = import_preview_fixture().await;
            let (base, server) = locust_server::start_test_server(http_state.clone()).await;
            let path = directory
                .path()
                .join("languages.catalog")
                .to_string_lossy()
                .into_owned();
            let before = import_preview_rows(&native_state);
            let http_before = import_preview_rows(&http_state);
            let wrong = import_preview_catalog(format)
                .replace("Language: es", "Language: fr")
                .replace("target-language=\"es\"", "target-language=\"fr\"")
                .replace("xml:lang=\"es\"", "xml:lang=\"fr\"");
            std::fs::write(&path, &wrong).unwrap();
            let native = preview_import_file(&native_state, format.into(), path.clone(), true)
                .await
                .unwrap_err();
            let (status, body) = http_import_preview(
                &base,
                format,
                "preview",
                &serde_json::json!({"content": wrong}),
            )
            .await;
            assert_eq!(status, 400);
            assert_eq!(body, native.as_bytes());
            assert!(native.contains("does not match project"));
            let error = apply_import_translations(&native_state, format.into(), path.clone(), true)
                .await
                .unwrap_err();
            assert_eq!(
                error, native,
                "compatibility import cannot override a mismatch"
            );
            assert_eq!(import_preview_rows(&native_state), before);
            assert_eq!(import_preview_rows(&http_state), http_before);

            let content = import_preview_catalog(format)
                .replace("\"Language: es\\n\"", "")
                .replace("source-language=\"en\" target-language=\"es\"", "")
                .replace("srclang=\"en\"", "");
            std::fs::write(&path, &content).unwrap();
            let native_plan = preview_import_file(&native_state, format.into(), path.clone(), true)
                .await
                .unwrap();
            let (status, body) = http_import_preview(
                &base,
                format,
                "preview",
                &serde_json::json!({"content": content}),
            )
            .await;
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            let http_plan: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(native_plan["languages"], http_plan["languages"]);
            assert_eq!(native_plan["languages"]["requires_confirmation"], true);
            let native_error = apply_import_file_preview(
                &native_state,
                format.into(),
                path.clone(),
                true,
                native_plan["plan_token"].as_str().unwrap().into(),
                false,
            )
            .await
            .unwrap_err();
            let (status, body) = http_import_preview(
                &base,
                format,
                "apply",
                &serde_json::json!({
                    "content": content, "plan_token": http_plan["plan_token"],
                }),
            )
            .await;
            assert_eq!(status, 400);
            assert_eq!(body, native_error.as_bytes());
            assert_eq!(import_preview_rows(&native_state), before);
            assert_eq!(import_preview_rows(&http_state), http_before);
            let native = apply_import_file_preview(
                &native_state,
                format.into(),
                path,
                true,
                native_plan["plan_token"].as_str().unwrap().into(),
                true,
            )
            .await
            .unwrap();
            let (status, body) = http_import_preview(&base, format, "apply", &serde_json::json!({
                "content": content, "plan_token": http_plan["plan_token"], "allow_undeclared_language": true,
            })).await;
            assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
            let http: serde_json::Value = serde_json::from_slice(&body).unwrap();
            assert_eq!(native, http);
            server.abort();
            let _ = server.await;
        }
    }

    #[tokio::test]
    async fn import_preview_native_refuses_changed_catalog_options_rows_or_project() {
        for change in [
            "catalog",
            "malformed",
            "empty",
            "options",
            "translation",
            "status",
            "source",
            "project",
            "closed_project",
        ] {
            let (directory, state) = import_preview_fixture().await;
            let input = directory.path().join("catalog.po");
            let content = import_preview_catalog("po");
            std::fs::write(&input, &content).unwrap();
            let path = input.to_string_lossy().into_owned();
            let preview = preview_import_file(&state, "po".into(), path.clone(), false)
                .await
                .unwrap();
            match change {
                "catalog" => std::fs::write(&input, format!("{content}\n")).unwrap(),
                "malformed" => std::fs::write(&input, "msgctxt \"unterminated").unwrap(),
                "empty" => std::fs::write(&input, "").unwrap(),
                "missing_file" => std::fs::remove_file(&input).unwrap(),
                "invalid_utf8" => std::fs::write(&input, [0xff]).unwrap(),
                "options" => {}
                "closed_project" => *state.current_project.write().await = None,
                "project" => {
                    state.current_project.write().await.as_mut().unwrap().path =
                        "other-project".into()
                }
                _ => {
                    let mut entry = state.db.get_entry("replace").unwrap().unwrap();
                    match change {
                        "translation" => entry.translation = Some("Concurrent edit".into()),
                        "status" => entry.status = StringStatus::Approved,
                        "source" => entry.source = "Concurrent source edit".into(),
                        _ => unreachable!(),
                    }
                    state.db.save_entries(&[entry]).unwrap();
                }
            }
            let before = import_preview_rows(&state);
            let error = apply_import_file_preview(
                &state,
                "po".into(),
                path,
                change == "options",
                preview["plan_token"].as_str().unwrap().into(),
                false,
            )
            .await
            .unwrap_err();
            assert!(error.contains("stale import plan"), "{change}: {error}");
            assert!(error.contains("Preview again"), "{error}");
            assert_eq!(import_preview_rows(&state), before, "{change}");
        }
    }

    #[tokio::test]
    async fn import_preview_native_and_http_share_guard_and_validation() {
        let (directory, state) = import_preview_fixture().await;
        let (base, server) = locust_server::start_test_server(state.clone()).await;
        let input = directory.path().join("catalog.po");
        let content = import_preview_catalog("po");
        std::fs::write(&input, &content).unwrap();
        let path = input.to_string_lossy().into_owned();
        let preview = preview_import_file(&state, "po".into(), path.clone(), true)
            .await
            .unwrap();
        let held = try_project_operation(&state).unwrap();
        let before = import_preview_rows(&state);
        assert_eq!(
            preview_import_file(&state, "po".into(), path.clone(), true)
                .await
                .unwrap_err(),
            locust_server::PROJECT_BUSY_MESSAGE
        );
        assert_eq!(
            apply_import_file_preview(
                &state,
                "po".into(),
                path.clone(),
                true,
                preview["plan_token"].as_str().unwrap().into(),
                false,
            )
            .await
            .unwrap_err(),
            locust_server::PROJECT_BUSY_MESSAGE
        );
        for operation in ["preview", "apply"] {
            let (status, body) = http_import_preview(
                &base,
                "po",
                operation,
                &serde_json::json!({
                    "content": content, "keep_existing": true, "plan_token": preview["plan_token"],
                }),
            )
            .await;
            assert_eq!(status, 409);
            assert_eq!(body, locust_server::PROJECT_BUSY_MESSAGE.as_bytes());
        }
        drop(held);
        for (format, content) in [
            ("po", "msgid \"unterminated"),
            ("xliff", "<xliff>"),
            ("tmx", "<tmx>"),
            ("unknown", "text"),
        ] {
            std::fs::write(&input, content).unwrap();
            let error = preview_import_file(&state, format.into(), path.clone(), true)
                .await
                .unwrap_err();
            let (status, body) = http_import_preview(
                &base,
                format,
                "preview",
                &serde_json::json!({
                    "content": content, "keep_existing": true,
                }),
            )
            .await;
            assert_eq!(status, 400);
            assert_eq!(body, error.as_bytes(), "{format}");
            assert_eq!(import_preview_rows(&state), before);
        }
        std::fs::write(&input, "").unwrap();
        let native = preview_import_file(&state, "po".into(), path, true)
            .await
            .unwrap();
        let (status, body) = http_import_preview(
            &base,
            "po",
            "preview",
            &serde_json::json!({"content": "", "keep_existing": true}),
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(
            native,
            serde_json::from_slice::<serde_json::Value>(&body).unwrap()
        );
        assert_eq!(import_preview_rows(&state), before);
        server.abort();
        let _ = server.await;
    }

    #[tokio::test]
    async fn injection_requires_an_open_project() {
        let state = locust_server::create_test_state();
        state
            .db
            .save_entries(&[translated_entry("leftover", "Hello", "Hola")])
            .unwrap();
        let before = serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap();
        let recordings_before = state.db.list_recorded_langs().unwrap();
        let game_guard = tempfile::Builder::new()
            .prefix("locust_inject_")
            .tempdir()
            .unwrap();
        let game = game_guard.path().to_path_buf();
        let file = game.join("story.html");
        let original = b"<p>Hello</p>";
        std::fs::write(&file, original).unwrap();

        for direct in [false, true] {
            let params = InjectParams {
                project_path: game.to_string_lossy().into_owned(),
                format_id: "html-game".into(),
                mode: None,
                languages: vec!["es".into()],
                output_dir: None,
                direct,
                require_binary_slot_fit: false,
            };
            assert_eq!(
                apply_run_inject(params, &state).await.unwrap_err(),
                "no project open"
            );
            assert_eq!(
                serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap(),
                before
            );
            assert_eq!(state.db.list_recorded_langs().unwrap(), recordings_before);
            assert_eq!(std::fs::read(&file).unwrap(), original);
        }
        std::fs::remove_dir_all(&game).unwrap();
    }

    #[tokio::test]
    async fn glossary_entry_baseline_rejects_stale_or_deleted_and_accepts_matching() {
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo::default());
        let expected = glossary_entry();
        let draft = GlossaryEntry {
            translation: "Vida".into(),
            context: None,
            case_sensitive: false,
            ..expected.clone()
        };
        for field in ["translation", "context", "case", "deleted"] {
            let mut current = expected.clone();
            match field {
                "translation" => current.translation = "Salud".into(),
                "context" => current.context = None,
                "case" => current.case_sensitive = false,
                "deleted" => {}
                _ => unreachable!(),
            }
            state.glossary.add_entry(&current).unwrap();
            if field == "deleted" {
                state.glossary.delete("HP", "en-es").unwrap();
            }
            let before = serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap();
            assert_eq!(apply_add_glossary_entry(&state, &draft, Some(Path::new(":memory:")), Some(&expected)).await.unwrap_err(),
                "glossary entry changed or was deleted since editing began; cancel and reopen the entry to review the latest version");
            assert_eq!(
                serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap(),
                before,
                "{field}"
            );
        }
        state.glossary.add_entry(&expected).unwrap();
        for entry in [&expected, &draft] {
            apply_add_glossary_entry(&state, entry, None, Some(&expected))
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap(),
                serde_json::json!([entry])
            );
        }
    }

    #[tokio::test]
    async fn glossary_add_preserves_case_sensitive_and_context() {
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo::default());
        for context in [Some("  Organization title\nUSA  "), Some(""), None] {
            let entry = GlossaryEntry {
                term: "US".into(),
                translation: "EEUU".into(),
                lang_pair: "en-es".into(),
                context: context.map(str::to_owned),
                case_sensitive: true,
            };
            apply_add_glossary_entry(&state, &entry, None, None)
                .await
                .unwrap();
            let entries = apply_get_glossary(&state, "en-es").await.unwrap();
            assert_eq!(entries.len(), 1);
            assert_eq!(
                serde_json::to_value(&entries[0]).unwrap(),
                serde_json::to_value(&entry).unwrap()
            );
        }
    }

    async fn glossary_project_pair() -> (tempfile::TempDir, Arc<AppState>, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a.locust.db");
        let b = dir.path().join("b.locust.db");
        let state = locust_server::create_test_state_with_db(&a);
        state.glossary.add("HP", "A health", "en-es", None).unwrap();
        locust_core::database::Database::open(&b)
            .unwrap()
            .save_glossary_entry(&glossary_entry())
            .unwrap();
        *state.current_project.write().await = Some(ProjectInfo {
            database_path: Some(a),
            ..Default::default()
        });
        (dir, state, b)
    }

    fn glossary_entry() -> GlossaryEntry {
        GlossaryEntry {
            term: "HP".into(),
            translation: "B health".into(),
            lang_pair: "en-es".into(),
            context: Some("B only".into()),
            case_sensitive: true,
        }
    }

    fn glossary_snapshot(path: &Path) -> serde_json::Value {
        serde_json::to_value(
            locust_core::database::Database::open(path)
                .unwrap()
                .get_glossary("en-es")
                .unwrap(),
        )
        .unwrap()
    }

    #[tokio::test]
    async fn glossary_stale_add_changes_neither_project() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_a = glossary_snapshot(&a);
        let before_b = glossary_snapshot(&b);
        {
            let _opening = try_project_operation(&state).unwrap();
            state.db.reopen(&b).unwrap();
            state
                .current_project
                .write()
                .await
                .as_mut()
                .unwrap()
                .database_path = Some(b.clone());
        }
        assert_eq!(
            apply_add_glossary_entry(&state, &glossary_entry(), Some(&a), None)
                .await
                .unwrap_err(),
            "project changed before glossary mutation; retry"
        );
        assert_eq!(glossary_snapshot(&a), before_a);
        assert_eq!(glossary_snapshot(&b), before_b);
    }

    #[tokio::test]
    async fn glossary_reserved_add_including_legacy_changes_nothing() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_a = glossary_snapshot(&a);
        let before_b = glossary_snapshot(&b);
        let _opening = try_project_operation(&state).unwrap();
        for swapped in [false, true] {
            if swapped {
                state.db.reopen(&b).unwrap();
            }
            for expected in [Some(a.as_path()), None] {
                assert_eq!(
                    apply_add_glossary_entry(&state, &glossary_entry(), expected, None)
                        .await
                        .unwrap_err(),
                    locust_server::PROJECT_BUSY_MESSAGE
                );
                assert_eq!(glossary_snapshot(&a), before_a);
                assert_eq!(glossary_snapshot(&b), before_b);
            }
        }
    }

    #[tokio::test]
    async fn glossary_matching_and_legacy_add_succeed() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_b = glossary_snapshot(&b);
        for expected in [Some(a.as_path()), None] {
            let mut entry = glossary_entry();
            entry.translation = format!("Updated {}", expected.is_some());
            apply_add_glossary_entry(&state, &entry, expected, None)
                .await
                .unwrap();
            assert_eq!(
                serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap(),
                serde_json::json!([entry])
            );
            assert_eq!(glossary_snapshot(&b), before_b);
            assert!(try_project_operation(&state).is_ok());
        }
    }

    #[tokio::test]
    async fn glossary_identity_checks_the_live_database_before_add() {
        let (_dir, state, b) = glossary_project_pair().await;
        let a = state.db.path();
        let before_a = glossary_snapshot(&a);
        let before_b = glossary_snapshot(&b);
        state.db.reopen(&b).unwrap();
        for expected in [a.as_path(), b.as_path()] {
            assert_eq!(
                apply_add_glossary_entry(&state, &glossary_entry(), Some(expected), None)
                    .await
                    .unwrap_err(),
                "project changed before glossary mutation; retry"
            );
            assert_eq!(glossary_snapshot(&a), before_a);
            assert_eq!(glossary_snapshot(&b), before_b);
        }
    }

    #[tokio::test]
    async fn glossary_requires_an_open_project() {
        let state = locust_server::create_test_state();
        state
            .db
            .save_entries(&[translated_entry("leftover", "Hello", "Hola")])
            .unwrap();
        state.glossary.add("HP", "PV", "en-es", None).unwrap();
        let before = serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap();
        let row_before = serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap();
        let new_entry = GlossaryEntry {
            term: "MP".into(),
            translation: "PM".into(),
            lang_pair: "en-es".into(),
            context: None,
            case_sensitive: false,
        };

        assert_eq!(
            apply_get_glossary(&state, "en-es").await.unwrap_err(),
            "no project open"
        );
        assert_eq!(
            apply_add_glossary_entry(&state, &new_entry, None, None)
                .await
                .unwrap_err(),
            "no project open"
        );
        assert_eq!(
            serde_json::to_value(state.glossary.get_all("en-es").unwrap()).unwrap(),
            before
        );
        assert_eq!(
            serde_json::to_value(state.db.get_entry("leftover").unwrap()).unwrap(),
            row_before
        );
    }

    #[tokio::test]
    async fn open_project_db_switches_without_extract_or_touching_source() {
        let dir_guard = tempfile::Builder::new()
            .prefix("locust_opendb_t_")
            .tempdir()
            .unwrap();
        let dir = dir_guard.path().to_path_buf();
        let source_path = dir.join("source.locust.db");
        {
            let src = locust_core::database::Database::open(&source_path).unwrap();
            src.save_entries(&[
                translated_entry("a", "Hello", "Hola"),
                StringEntry::new("b", "World", PathBuf::from("data/a.json")),
            ])
            .unwrap();
            drop(src);
        }

        let state = locust_server::create_test_state_with_db(&source_path);
        *state.current_project.write().await = Some(ProjectInfo {
            path: PathBuf::from("/tmp/original-game"),
            format_id: "rpgmaker-mv".into(),
            name: "original-game".into(),
            extraction_warnings: Vec::new(),
            ..Default::default()
        });

        let pivot = dir.join("pivoted.locust.db");
        assert_eq!(state.db.pivot_to(&pivot).unwrap().entries, 1);

        let game = dir.join("PivotedGame");
        std::fs::create_dir_all(&game).unwrap();

        let out = apply_open_project_db(
            &state,
            pivot.to_string_lossy().into_owned(),
            game.to_string_lossy().into_owned(),
            "rpgmaker-mv".into(),
        )
        .await
        .unwrap();

        assert_eq!(out.total_strings, 1);
        assert_eq!(out.added, 0);
        assert_eq!(out.updated, 0);
        assert_eq!(out.stale_source_reset, 0);
        assert_eq!(out.removed, 0);
        assert_eq!(out.preserved_translations, 0);
        assert_eq!(out.format_id, "rpgmaker-mv");
        assert_eq!(out.project_name, "PivotedGame");
        assert_eq!(out.database_path, pivot.to_string_lossy());

        let live = state.db.get_entries(&EntryFilter::default()).unwrap();
        assert_eq!(live.len(), 1);
        assert_eq!(live[0].source, "Hola");

        let cur = state.current_project.read().await.clone().unwrap();
        assert_eq!(cur.name, "PivotedGame");
        assert_eq!(cur.format_id, "rpgmaker-mv");
        assert_eq!(cur.database_path.as_ref(), Some(&pivot));
        assert_eq!(cur.supported_modes, out.supported_modes);
        assert!(out.persistence_warning.is_none());
        let saved = locust_core::config::AppConfig::load(&state.config_path).unwrap();
        assert_eq!(
            saved.recent_projects[0].database_path.as_ref(),
            Some(&pivot)
        );

        let src = locust_core::database::Database::open(&source_path).unwrap();
        let src_rows = src.get_entries(&EntryFilter::default()).unwrap();
        assert_eq!(src_rows.len(), 2);
        assert_eq!(
            src_rows.iter().find(|e| e.id == "a").unwrap().source,
            "Hello"
        );
        drop(src);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn open_project_db_rejects_non_locust_and_keeps_current() {
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo {
            path: PathBuf::from("/tmp/original-game"),
            format_id: "rpgmaker-mv".into(),
            name: "original-game".into(),
            extraction_warnings: Vec::new(),
            ..Default::default()
        });
        state
            .db
            .save_entries(&[translated_entry("keep", "Hello", "Hola")])
            .unwrap();

        let other_guard = tempfile::Builder::new()
            .prefix("locust_opendb_tauri_bad_")
            .tempdir()
            .unwrap();
        let other = other_guard.path().join("fixture.db");
        std::fs::write(&other, b"not-a-sqlite-database").unwrap();

        let err = apply_open_project_db(
            &state,
            other.to_string_lossy().into_owned(),
            "/tmp/game".into(),
            "rpgmaker-mv".into(),
        )
        .await
        .expect_err("must reject");
        assert!(
            err.to_lowercase().contains("not a locust project database"),
            "{err}"
        );

        let cur = state.current_project.read().await.clone().unwrap();
        assert_eq!(cur.name, "original-game");
        assert_eq!(state.db.get_entry("keep").unwrap().unwrap().source, "Hello");
        assert_eq!(std::fs::read(&other).unwrap(), b"not-a-sqlite-database");
        let _ = std::fs::remove_file(&other);
    }

    #[tokio::test]
    async fn open_project_db_rejects_missing_file() {
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo {
            path: PathBuf::from("/tmp/original-game"),
            format_id: "rpgmaker-mv".into(),
            name: "original-game".into(),
            extraction_warnings: Vec::new(),
            ..Default::default()
        });
        let missing = std::env::temp_dir().join(format!(
            "locust_opendb_tauri_missing_{}.locust.db",
            uuid::Uuid::new_v4()
        ));
        let err = apply_open_project_db(
            &state,
            missing.to_string_lossy().into_owned(),
            "/tmp/game".into(),
            "rpgmaker-mv".into(),
        )
        .await
        .expect_err("must reject");
        assert!(
            err.to_lowercase().contains("project not found")
                || err.to_lowercase().contains("not found"),
            "{err}"
        );
        let cur = state.current_project.read().await.clone().unwrap();
        assert_eq!(cur.name, "original-game");
        assert_eq!(state.db.path(), PathBuf::from(":memory:"));
    }

    #[tokio::test]
    async fn open_project_db_cannot_switch_during_an_owned_operation() {
        let state = locust_server::create_test_state();
        state
            .db
            .save_entries(&[translated_entry("keep", "Japanese source", "English")])
            .unwrap();
        let operation = try_project_operation(&state).unwrap();
        let error = apply_open_project_db(
            &state,
            "not-read-while-busy.locust.db".into(),
            "not-read-while-busy".into(),
            "rpgmaker-mv".into(),
        )
        .await
        .expect_err("another operation owns this project");
        assert_eq!(error, locust_server::PROJECT_BUSY_MESSAGE);
        assert_eq!(
            state.db.get_entry("keep").unwrap().unwrap().source,
            "Japanese source"
        );
        assert_eq!(state.db.path(), PathBuf::from(":memory:"));
        drop(operation);
        let error = apply_open_project_db(
            &state,
            format!("missing-{}.locust.db", uuid::Uuid::new_v4()),
            "missing-game".into(),
            "rpgmaker-mv".into(),
        )
        .await
        .expect_err("missing database");
        assert_ne!(error, locust_server::PROJECT_BUSY_MESSAGE);
        assert!(
            try_project_operation(&state).is_ok(),
            "failed open must release its reservation"
        );
    }

    #[tokio::test]
    async fn open_project_db_rejects_unknown_format() {
        let (_db_path_guard, db_path) =
            write_tauri_locust_db(&[translated_entry("a", "Hello", "Hola")]);
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo {
            path: PathBuf::from("/tmp/original-game"),
            format_id: "rpgmaker-mv".into(),
            name: "original-game".into(),
            extraction_warnings: Vec::new(),
            ..Default::default()
        });
        let err = apply_open_project_db(
            &state,
            db_path.to_string_lossy().into_owned(),
            "/tmp/game".into(),
            "not-a-format".into(),
        )
        .await
        .expect_err("must reject");
        assert!(err.contains("not-a-format"), "{err}");
        let cur = state.current_project.read().await.clone().unwrap();
        assert_eq!(cur.name, "original-game");
        assert_eq!(state.db.path(), PathBuf::from(":memory:"));
        drop(state);
        let _ = std::fs::remove_file(&db_path);
    }

    #[tokio::test]
    async fn prefer_saved_open_skips_extract_after_source_change() {
        let game_guard = tempfile::Builder::new()
            .prefix("locust_prefer_saved_")
            .tempdir()
            .unwrap();
        let game = game_guard.path().join("game");
        std::fs::create_dir(&game).unwrap();
        std::fs::write(game.join("story.html"), "<p>Hello</p>").unwrap();
        let state = locust_server::create_test_state();
        let first = apply_open_project(
            &state,
            game.to_string_lossy().into_owned(),
            Some("html-game".into()),
            false,
        )
        .await
        .unwrap();
        let hero = state
            .db
            .get_entries(&EntryFilter::default())
            .unwrap()
            .into_iter()
            .find(|e| e.source == "Hello")
            .unwrap();
        assert!(state
            .db
            .save_translation(&hero.id, "Hola", "mock")
            .await
            .unwrap());
        std::fs::write(game.join("story.html"), "<p>Hello, traveler</p>").unwrap();

        let saved = apply_open_project(
            &state,
            game.to_string_lossy().into_owned(),
            Some("html-game".into()),
            true,
        )
        .await
        .unwrap();
        assert_eq!(saved.stale_source_reset, 0);
        assert_eq!(saved.database_path, first.database_path);
        assert_eq!(
            state.db.get_entry(&hero.id).unwrap().unwrap().source,
            "Hello"
        );

        let explicit = apply_open_project(
            &state,
            game.to_string_lossy().into_owned(),
            Some("html-game".into()),
            false,
        )
        .await
        .unwrap();
        assert_eq!(explicit.stale_source_reset, 1);
        drop(state);
        let _ = std::fs::remove_file(&first.database_path);
        let _ = std::fs::remove_dir_all(&game);
    }

    #[tokio::test]
    async fn update_project_takes_the_translation_to_the_new_version() {
        let fixture = tempfile::tempdir().unwrap();
        let folder = |name: &str| {
            let game = fixture.path().join(name);
            std::fs::create_dir(&game).unwrap();
            std::fs::write(game.join("story.html"), "<p>Hello</p>").unwrap();
            game.to_string_lossy().into_owned()
        };
        let (old, new) = (folder("game 1"), folder("game 2"));
        let state = locust_server::create_test_state();
        let html = || "html-game".to_string();
        let opened = apply_open_project(&state, old.clone(), Some(html()), false)
            .await
            .unwrap();
        let rows = state.db.get_entries(&EntryFilter::default()).unwrap();
        let hero = rows.into_iter().find(|e| e.source == "Hello").unwrap();
        state
            .db
            .save_translation(&hero.id, "Hola", "mock")
            .await
            .unwrap();
        let updated = apply_update_project(&state, opened.database_path, old, new, html())
            .await
            .unwrap();
        assert_eq!(updated.project_name, "game 2");
        let kept = state.db.get_entry(&hero.id).unwrap().unwrap();
        assert_eq!(kept.translation.as_deref(), Some("Hola"));
        assert_eq!(
            state.current_project.read().await.clone().unwrap().name,
            "game 2"
        );
    }

    #[tokio::test]
    async fn xai_auth_poll_expired_entry_is_removed() {
        use locust_providers::xai_oauth::DeviceCode;
        use locust_server::{XaiAuthStatus, XaiPendingAuth};
        use std::sync::Arc;

        let state = locust_server::create_test_state();
        let handle = "expired-handle".to_string();
        state.xai_pending.insert(
            handle.clone(),
            XaiPendingAuth {
                device: Arc::new(DeviceCode::from_parts(
                    "raw-device-must-not-leak",
                    "CODE",
                    "https://auth.x.ai/device",
                    5,
                    1,
                    1,
                )),
                last_poll: None,
            },
        );
        let resp = poll_xai_device_login(&state, &handle).await.unwrap();
        assert_eq!(resp.status, XaiAuthStatus::Expired);
        assert!(state.xai_pending.get(&handle).is_none());
        let err = poll_xai_device_login(&state, &handle)
            .await
            .expect_err("consumed handle");
        assert!(err.to_lowercase().contains("not found"), "{err}");
    }
}

#[cfg(test)]
mod text_fit_tests {
    use super::*;
    use locust_core::text_fit::TextFitRequest;
    use serde_json::{json, Value};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    async fn http_estimate(base: &str, request: &TextFitRequest) -> (u16, Vec<u8>) {
        let address = base.strip_prefix("http://").unwrap();
        let body = serde_json::to_vec(request).unwrap();
        let mut connection = tokio::net::TcpStream::connect(address).await.unwrap();
        let headers = format!("POST /api/text-fit HTTP/1.1\r\nHost: {address}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", body.len());
        connection.write_all(headers.as_bytes()).await.unwrap();
        connection.write_all(&body).await.unwrap();
        let mut response = Vec::new();
        connection.read_to_end(&mut response).await.unwrap();
        let split = response
            .windows(4)
            .position(|bytes| bytes == b"\r\n\r\n")
            .unwrap();
        let status = std::str::from_utf8(&response[..split])
            .unwrap()
            .split_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, response[split + 4..].to_vec())
    }

    #[tokio::test]
    async fn text_fit_native_http_refresh_parity_and_metric_reuse() {
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo {
            path: "owned-game".into(),
            ..Default::default()
        });
        let row = StringEntry::new("owned#cmd_1#msg", "iii", "any.asset".into())
            .with_format_id("rpgmaker-mv")
            .with_tags(vec!["dialogue".into()]);
        state.db.save_entries(std::slice::from_ref(&row)).unwrap();
        let before = serde_json::to_value(state.db.get_entry(&row.id).unwrap()).unwrap();
        let mut wire_request = json!({
            "entry_id": row.id,
            "font_path": Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../crates/core/tests/fixtures/proportional-latin.ttf"),
            "font_size_px": 20.0,
            "usable_width_px": 30.0,
            "draft_text": "WWW",
        });
        let request: TextFitRequest = serde_json::from_value(wire_request.clone()).unwrap();
        let expected = apply_text_fit(&state, request).await.unwrap();
        wire_request["refresh_font"] = true.into();
        let request: TextFitRequest = serde_json::from_value(wire_request).unwrap();
        let (base, server) = locust_server::start_test_server(state.clone()).await;
        let native = apply_text_fit(&state, request.clone()).await.unwrap();
        let (status, body) = http_estimate(&base, &request).await;
        assert_eq!(status, 200);
        assert_eq!(native, expected);
        assert_eq!(
            serde_json::from_slice::<Value>(&body).unwrap(),
            json!(native)
        );
        let stats = state.text_fit_cache.lock().unwrap().stats();
        assert_eq!(
            stats.font_reads, 3,
            "one warmup and one reread per transport"
        );
        assert_eq!(stats.font_parses, 1);
        assert_eq!(
            serde_json::to_value(state.db.get_entry(&row.id).unwrap()).unwrap(),
            before
        );
        server.abort();
    }

    #[tokio::test]
    async fn text_fit_native_http_parity_and_read_only() {
        let state = locust_server::create_test_state();
        *state.current_project.write().await = Some(ProjectInfo {
            path: "owned-game".into(),
            format_id: "rpgmaker-mv".into(),
            name: "Owned".into(),
            ..Default::default()
        });
        let mut row = StringEntry::new(
            "owned#event_1#page_0#cmd_1#msg",
            "あ\nHola\n",
            "any.asset".into(),
        )
        .with_format_id("rpgmaker-mv")
        .with_tags(vec!["dialogue".into()]);
        row.translation = Some("Saved".into());
        row.status = StringStatus::Approved;
        state.db.save_entries(std::slice::from_ref(&row)).unwrap();
        let snapshot = || json!({"row":state.db.get_entry(&row.id).unwrap(),"history":state.db.get_string_history(&row.id, 50).unwrap()});
        let before = snapshot();
        let (base, server) = locust_server::start_test_server(state.clone()).await;
        let mut request = TextFitRequest {
            entry_id: row.id.clone(),
            font_path: Path::new(env!("CARGO_MANIFEST_DIR"))
                .join("../../../crates/cli/tests/fixtures/synthetic-ascii.ttf"),
            font_size_px: 28.0,
            usable_width_px: 56.0,
            draft_text: Some("Hola\n WWW \n".into()),
            refresh_font: false,
        };
        {
            let _operation = try_project_operation(&state).unwrap();
            let native = apply_text_fit(&state, request.clone()).await.unwrap();
            let (status, body) = http_estimate(&base, &request).await;
            assert_eq!(status, 200);
            assert_eq!(
                serde_json::from_slice::<Value>(&body).unwrap(),
                serde_json::to_value(native).unwrap()
            );
            assert_eq!(snapshot(), before);
        }
        // Same serialized request crosses both actual HTTP and the native
        // command's implementation (Tauri State constructors are private).
        for scenario in 0..5 {
            match scenario {
                1 => request.draft_text = None,
                2 => request.font_path = "".into(),
                3 => request.font_size_px = 0.0,
                4 => request.draft_text = Some("A".repeat(16_385)),
                _ => {}
            }
            let native = apply_text_fit(&state, request.clone()).await;
            let (status, body) = http_estimate(&base, &request).await;
            match native {
                Ok(result) => {
                    assert_eq!(status, 200);
                    assert_eq!(
                        serde_json::from_slice::<Value>(&body).unwrap(),
                        serde_json::to_value(result).unwrap()
                    );
                }
                Err(error) => {
                    assert_eq!(status, 400);
                    assert_eq!(body, error.as_bytes());
                }
            }
            assert_eq!(snapshot(), before);
        }
        request.draft_text = Some("Hello".into());
        row.metadata.clear();
        state.db.save_entries(std::slice::from_ref(&row)).unwrap();
        let native_error = apply_text_fit(&state, request.clone()).await.unwrap_err();
        let (status, body) = http_estimate(&base, &request).await;
        assert_eq!(status, 400);
        assert_eq!(body, native_error.as_bytes());
        *state.current_project.write().await = None;
        assert_eq!(
            apply_text_fit(&state, request.clone()).await.unwrap_err(),
            "no project open"
        );
        let (status, body) = http_estimate(&base, &request).await;
        assert_eq!(status, 400);
        assert_eq!(body, b"no project open");
        server.abort();
    }
}
