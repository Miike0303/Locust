import { trackTranslationWrite, trackValidation } from "./translationWrites";
import { IS_TAURI } from "./runtime";
import { refreshGameState } from "./queryClient";
import { invoke } from "@tauri-apps/api/core";
import { addLog } from "../stores/logStore";
import { useProjectStore } from "../stores/projectStore";
import { t } from "./i18n";
import { ApiError, isMalformedPoStringError, normalizeProviderHealth, type ProviderHealthPayload } from "./apiError";
import { mergeRequestInit } from "./requestInit";
import {
  PIVOT_OPEN_DB_HTTP_PATH,
  PIVOT_OPEN_DB_TAURI_CMD,
  pivotOpenDbHttpBody,
  pivotOpenDbTauriArgs,
} from "./pivot";
import { projectOpenHttpBody, projectOpenTauriArgs } from "./openProjectFlow";
import type { SpeakerOwner, SpeakerGroups } from "./speakers";

/** Tauri invoke that localizes stable English error bodies for UI toasts. */
async function tauriInvoke<T>(cmd: string, args?: Record<string, unknown>): Promise<T> {
  try {
    return await invoke<T>(cmd, args);
  } catch (e) {
    const raw = e instanceof Error ? e.message : String(e);
    if (isMalformedPoStringError(raw)) {
      addLog("error", t("activity.api.tauriError", { cmd }), raw, "api");
    }
    throw new ApiError(raw);
  }
}

// ─── HTTP fallback helpers ────────────────────────────────────────────────
let _serverPort = 7842;
let _basePromise: Promise<string> | null = null;

async function getBaseUrl(): Promise<string> {
  if (IS_TAURI) {
    try {
      _serverPort = await invoke<number>("get_server_port");
    } catch {
      // Fallback may serve this call, but must not be memoized — sidecar may still be booting.
      _basePromise = null;
      return `http://localhost:${_serverPort}/api`;
    }
    return `http://localhost:${_serverPort}/api`;
  }
  return import.meta.env.DEV ? "/api" : `http://localhost:7842/api`;
}

function baseUrl(): Promise<string> {
  if (!_basePromise) _basePromise = getBaseUrl();
  return _basePromise;
}

function unreachableBackend(base: string, path: string): Error {
  const msg = t("api.unreachable", { base });
  addLog("error", t("activity.api.unreachable", { path }), msg, "api");
  return new Error(msg);
}

/** Requests that change the open project, or its game with the texts of it. */
const CHANGES_PROJECT = /^\/(strings|validat|translate\/start$|inject$|register-lang$|import|memory|pivot$)/;

/** Another browser tab can open another project in the same server, which then refuses these. */
function inThisProject(path: string, options?: RequestInit) {
  const init = mergeRequestInit(options);
  const database = useProjectStore.getState().project?.database_path;
  if (!IS_TAURI && database && options?.method && CHANGES_PROJECT.test(path)) {
    init.headers.set("X-Locust-Database", encodeURIComponent(database));
  }
  return init;
}

async function request<T>(path: string, options?: RequestInit, quietStatus?: number): Promise<T> {
  const base = await baseUrl();
  let res: Response;
  try {
    res = await fetch(`${base}${path}`, inThisProject(path, options));
  } catch (error) {
    if (options?.signal?.aborted) throw error;
    throw unreachableBackend(base, path);
  }
  // An expected status (for example 404 = no project open) is a signal, not an error.
  if (quietStatus !== undefined && res.status === quietStatus) return null as T;
  if (!res.ok) {
    const text = await res.text();
    addLog("error", t("activity.api.httpError", { status: res.status, path }), text, "api");
    throw new ApiError(`${res.status}: ${text}`);
  }
  // 204 / empty body (DELETE, some POSTs) — do not call res.json()
  if (res.status === 204) return undefined as T;
  const text = await res.text();
  if (!text) return undefined as T;
  try {
    return JSON.parse(text) as T;
  } catch {
    addLog("error", t("activity.api.invalidJson", { path }), text.slice(0, 500), "api");
    throw new Error(t("api.error.invalidJson", { path }));
  }
}

async function requestText(path: string): Promise<string> {
  const base = await baseUrl();
  let res: Response;
  try {
    res = await fetch(`${base}${path}`);
  } catch {
    throw unreachableBackend(base, path);
  }
  if (!res.ok) {
    const text = await res.text();
    throw new ApiError(`${res.status}: ${text}`);
  }
  return res.text();
}

// ─── Types ─────────────────────────────────────────────────────────────────

export type StringStatus = "pending" | "translated" | "reviewed" | "approved" | "error";
export type OutputMode = "replace" | "add";

export type FormatStability = "stable" | "experimental" | "comingsoon";

export interface PluginInfo {
  id: string; name: string; description: string;
  extensions: string[]; supported_modes: OutputMode[];
  stability?: FormatStability;
}

export interface ProviderInfo {
  id: string; name: string; is_free: boolean; requires_api_key: boolean;
  /** False when the server knows the provider but it is not registered yet (no API key). */
  configured?: boolean;
}

export interface ProjectInfo {
  path: string; format_id: string; name: string;
  extraction_warnings?: string[];
  persistence_warning?: string | null;
  /** From project open; drives Inject modal mode list. */
  supported_modes?: OutputMode[];
  /** Absolute .locust.db when known (pivot / open-db). */
  database_path?: string;
}

export interface ProjectOpenResponse {
  format_id: string; format_name: string; total_strings: number;
  extraction_warnings?: string[];
  persistence_warning?: string | null;
  project_path: string; project_name: string; supported_modes: OutputMode[];
  /** Absolute path of the SQLite project file for this open. */
  database_path?: string;
  added: number; updated: number; stale_source_reset: number;
  removed: number; preserved_translations: number;
  /** The project as it was before the game lost some translated lines. */
  project_copy?: string | null;
}

/** Matches core ProjectOpenPreflight on HTTP and Tauri. */
export type ProjectOpenPreflight =
  | { kind: "extract" }
  | { kind: "resume_available"; database_path: string; project_path: string; format_id: string }
  | { kind: "needs_attention"; reason: string };

export interface StringEntry {
  id: string; source: string; translation: string | null;
  file_path: string; context: string | null; tags: string[];
  /** Engine extract tags e.g. binary_slot: "utf8" | "utf16le" | "sjis" */
  metadata?: Record<string, unknown>;
  status: StringStatus; provider_used: string | null;
  char_limit: number | null; created_at: string;
  translated_at: string | null; reviewed_at: string | null;
}

export interface TextFitRequest {
  entry_id: string;
  font_path: string;
  font_size_px: number;
  usable_width_px: number;
  draft_text?: string;
  refresh_font?: boolean;
}

export interface TextFitLine {
  status: "within_width" | "exceeds_width" | "unavailable";
  advance_px: number | null;
  usable_width_px: number;
  reason: string | null;
}

export interface TextFitResponse {
  source: TextFitLine[];
  draft: TextFitLine[];
}

/** Read-only advance estimate. Tauri ownership is guarded by the caller. */
export const estimateTextFit = (body: TextFitRequest, signal?: AbortSignal): Promise<TextFitResponse> =>
  IS_TAURI
    ? tauriInvoke("text_fit", { request: body })
    : request("/text-fit", { method: "POST", body: JSON.stringify(body), signal });

export interface StringFilter {
  status?: string; file_path?: string; tag?: string;
  search?: string; limit?: number; offset?: number;
}

export interface StringsResponse {
  entries: StringEntry[]; total: number; offset: number; limit: number;
}

export interface ProjectStats {
  total: number; pending: number; translated: number;
  reviewed: number; approved: number; error: number;
  total_cost_usd: number;
  /** A run did not report all of its cost, so the total is a minimum. */
  cost_is_incomplete?: boolean;
  content_epoch?: string;
  content_revision?: number;
}

export interface FileStats {
  file_path: string;
  total: number; pending: number; translated: number;
  reviewed: number; approved: number; error: number;
}

export interface GlossaryEntry {
  term: string; translation: string; lang_pair: string;
  context: string | null; case_sensitive: boolean;
}

export interface BackupEntry {
  id: string; path: string; created_at: string;
  source_path: string; file_count: number; size_bytes: number;
}

export interface BackupListing {
  entries: BackupEntry[];
  unreadable: { id: string; error: string }[];
}

/** Serialized core RestorePreview for an advisory preview or a completed restore. */
export interface BackupRestoreReport {
  destination: string;
  replaced: string[];
  /** Those of `replaced` that no injection wrote, as after an update of the game. */
  changed_outside?: string[];
  recreated: string[];
  identical: string[];
  removed: string[];
  removed_directories: string[];
  kept: { path: string; reason: string }[];
}

/** Read values may include u64 context numbers outside JavaScript's exact range. */
export interface ModelPolicy {
  context_window?: number | null;
  input_usd_per_million?: number | null;
  output_usd_per_million?: number | null;
}
export interface ModelPolicyPatch {
  context_window?: number | null;
  input_usd_per_million?: number | null;
  output_usd_per_million?: number | null;
}

export interface AppConfig {
  model_overrides?: Record<string, Record<string, ModelPolicy>>;
  /** Protected startup fallback: original configuration could not be read. */
  load_warning?: string;
  providers: Record<string, any>;
  default_provider: string | null;
  default_source_lang: string;
  default_target_lang: string;
  default_batch_size: number | null;
  default_cost_limit: number | null;
  ui: { theme: string; font_size: number; show_source_column: boolean; table_row_height: number };
  recent_projects: {
    path: string;
    name: string;
    format_id: string;
    last_opened: string;
    /** When set, reopen via open-db (pivoted / saved project db). */
    database_path?: string | null;
  }[];
}

export interface TranslationStartParams {
  provider_id: string;
  /** Ordered fallbacks after the primary (optional; same chain rules as CLI --fallback). */
  fallback_provider_ids?: string[];
  options: {
    source_lang: string; target_lang: string; batch_size?: number;
    max_concurrent?: number; max_batch_tokens?: number | null; cost_limit_usd: number | null;
    game_context: string | null; use_glossary: boolean;
    use_memory: boolean; skip_approved: boolean;
    /** Script lines before each dialogue line sent as context; 0 disables. Omitted = backend default. */
    dialogue_window?: number;
    /** Exact catalog selectors intersect. Omitted = all; [] = none. */
    file_paths?: string[];
    entry_ids?: string[];
    /** Ordered catalog paths; never expands scope. */
    file_priority?: string[];
  };
}

/** Source-only approximation, not observed spend or a prompt-fit guarantee. */
export interface TranslationEstimate {
  provider_id: string;
  effective_model: string | null;
  /** Lossless decimal integers; do not coerce to JavaScript Number. */
  context_window: string | null;
  approximate_input_allowance: string | null;
  max_batch_tokens: string | null;
  batch_size: number;
  entry_count: number;
  source_bytes: number;
  estimated_cost_usd: number | null;
  cost_known: boolean;
  approximate: true;
}

export interface InjectParams {
  project_path: string;
  format_id: string;
  /** Replace/Add; ignored when `direct` is true. */
  mode?: OutputMode;
  languages: string[];
  output_dir?: string;
  /** In-place inject + injection recording for Patch → Pack (CLI `--direct`). */
  direct?: boolean;
  /** Replace copies only: refuse known binary-slot overflows before backup/output. */
  require_binary_slot_fit?: boolean;
}

/** Serde externally-tagged core::extraction::RecordOutcome. */
export type RecordOutcomeJson =
  | { Recorded: { files: number } }
  | { KeptPrevious: { recorded_at: string } }
  | "NothingRecorded";

export interface MultiLangReport {
  mode: OutputMode | "direct" | string;
  languages_processed: string[];
  languages_failed: [string, string][];
  backup_id: string;
  /** Exact backup associated with the preserved injection recording. */
  pristine_backup_id?: string | null;
  /** Absolute backup path when direct inject created one. */
  backup_path?: string | null;
  /** Exact per-language output roots recorded by Add/Replace injection. */
  injected_roots?: Record<string, string>;
  files_modified?: number;
  strings_written?: number;
  strings_skipped?: number;
  warnings?: string[];
  /** Paths plugins actually wrote (direct + per-lang nested under reports). */
  files_written?: string[];
  /** Per-language recording outcome (direct always; multi-lang when backend attaches it). */
  outcomes?: Array<[string, RecordOutcomeJson]>;
  reports: Record<string, any>;
}

/** Mirrors core::models::InjectionProvenanceReason (externally tagged). */
export type InjectionProvenanceReason =
  | { MalformedMetadata: { field: string } }
  | { MissingMetadata: { field: string } }
  | { InvalidCapacity: { encoding: string; capacity: number } }
  | { ConflictingEncodings: { slot_encoding: string; capacity_encoding: string } }
  | { CapacitySourceMismatch: { encoding: string; capacity: number } }
  | { UnencodableSource: { encoding: string } }
  | { UnsupportedTextAssetLayout: { layout: string } }
  | "ConflictingTextAssetMetadata"
  | { TextAssetGroupTooLarge: { max_members: number; max_original_bytes: number } }
  | "MissingTextAssetOriginal"
  | "TextAssetOriginalMismatch"
  | { TextAssetOriginalExceedsCapacity: { actual: number; capacity: number } }
  | { InvalidTextAssetOverhead: { overhead: number; original_bytes: number } }
  | { UnsupportedTextAssetReconstruction: { layout: string } };

/** Mirrors serde for core::models::ValidationKind (externally tagged). */
export type ValidationKind =
  | { MissingPlaceholder: { placeholder: string } }
  | { ExtraPlaceholder: { placeholder: string } }
  | { ExceedsCharLimit: { limit: number; actual: number } }
  | { ExceedsBinarySlot: { encoding: string; limit: number; actual: number } }
  | { UnencodableTranslation: { encoding: string } }
  | { InconsistentTranslation: { variants: number; common?: string | null } }
  | { NumberMismatch: { missing: string[]; extra: string[] } }
  | { JapaneseLeft: { text: string } }
  | { EngineCode: { code: string; missing: boolean } }
  | { InvalidInjectionProvenance: { reason?: InjectionProvenanceReason | null } }
  | "EmptyTranslation"
  | "InvalidInjectionProvenance"
  | "StaleTranslation"
  | "IdenticalToSource";

export interface ValidationIssue {
  entry_id: string;
  kind: ValidationKind;
  message: string;
  /** Optional source snippet (UI); not always present. */
  source?: string | null;
}

export interface ValidationReport {
  total_checked: number;
  issues_found: number;
  entries_with_issues: number;
  /** Counts by kind name, e.g. ExceedsBinarySlot, MissingPlaceholder */
  by_kind: Record<string, number>;
  issues: ValidationIssue[];
  /** Positions in `issues` of the ones that the user ignored; the counts include them. */
  ignored?: number[];
}

/** Persisted QA rows; ignored maps to the existing resolved column. */
export interface StoredValidationIssue {
  id: number;
  entry_id: string;
  kind: string;
  /** Externally tagged payload; absent when using an older server. */
  kind_data?: ValidationKind | null;
  message: string;
  ignored: boolean;
  /** The row changed after the check and does not have this issue any more. */
  solved?: boolean;
  source: string | null;
  translation: string | null;
  file_path: string | null;
}

export interface ValidationIssueFilter {
  kind?: string;
  include_ignored?: boolean;
  offset?: number;
  limit?: number;
}

export interface ValidationIssuesPage {
  issues: StoredValidationIssue[];
  total: number;
  offset: number;
  limit: number;
}

export type ValidationSummary = Record<string, { open: number; ignored: number }>;

/** Mirrors core::font_validation::FontCoverageReport */
export interface FontCoverageReport {
  font_path: string;
  font_name: string | null;
  face_index?: number;
  total_unique_chars: number;
  /** JSON chars as single-codepoint strings */
  missing_chars: string[];
  missing_count: number;
  coverage_percent: number;
  has_full_coverage: boolean;
}

export interface FontSuggestion {
  font_name: string;
  covers_scripts: string[];
  download_url: string;
  license: string;
}

export interface ValidationResponse {
  validation: ValidationReport;
  fonts: FontCoverageReport[];
  /** Noto (etc.) families that cover missing scripts — empty when fonts are fine. */
  font_suggestions?: FontSuggestion[];
  font_issues?: { font_path: string; message: string }[];
  font_limitations?: string;
}

export interface InjectionStatus {
  game_root: string;
  /** Committed transaction evidence; absent on older compatible servers. */
  applied?: AppliedInjection[];
  pending: null | {
    transaction_id: string;
    phase: "preparing" | "applying" | "committed_unrecorded" | "rolling_back";
    format: string;
    language: string | null;
    changed_files: number;
    backup_path: string;
    conflicts: { path: string; reason: string }[];
  };
}

export interface InjectionRecoveryReport {
  transaction_id: string | null;
  restored: number;
  removed: number;
  preserved_conflicts: string[];
  messages: string[];
}

/** Available even when an unfinished insertion prevents opening a project. */
export const getInjectionStatus = (gamePath: string) =>
  request<InjectionStatus>("/inject/status", {
    method: "POST", body: JSON.stringify({ game_path: gamePath }),
  });

export const recoverInjection = (gamePath: string, transactionId: string, force = false) =>
  request<InjectionRecoveryReport>("/inject/recover", {
    method: "POST",
    body: JSON.stringify({ game_path: gamePath, expected_transaction_id: transactionId, force }),
  }).finally(refreshGameState);

/** Human label for a ValidationKind discriminant. */
export function validationKindLabel(kind: ValidationKind): string {
  if (typeof kind === "string") return kind;
  if ("MissingPlaceholder" in kind) return "MissingPlaceholder";
  if ("ExtraPlaceholder" in kind) return "ExtraPlaceholder";
  if ("ExceedsCharLimit" in kind) return "ExceedsCharLimit";
  if ("ExceedsBinarySlot" in kind) return "ExceedsBinarySlot";
  if ("UnencodableTranslation" in kind) return "UnencodableTranslation";
  if ("InconsistentTranslation" in kind) return "InconsistentTranslation";
  if ("NumberMismatch" in kind) return "NumberMismatch";
  if ("JapaneseLeft" in kind) return "JapaneseLeft";
  if ("EngineCode" in kind) return "EngineCode";
  if ("InvalidInjectionProvenance" in kind) return "InvalidInjectionProvenance";
  return "Unknown";
}

/** UTF-8 / UTF-16LE byte length of text for inject-slot UI.
 *  JS strings are UTF-16 code units, so utf16le = length × 2.
 *  Shift-JIS needs a native encoder — live UI returns null; full check is Rust `validate`.
 */
export { encodedByteLen } from "./binaryBudget";

export interface ProgressEventStarted { type: "started"; total: number; job_id: string }
export interface ProgressEventBatchCompleted { type: "batch_completed"; completed: number; total: number; cost_so_far: number; cost_is_complete?: boolean; language: string | null }
export interface ProgressEventStringTranslated { type: "string_translated"; entry_id: string; translation: string }
export interface ProgressEventCompleted { type: "completed"; total_translated: number; remaining?: number; total_cost: number; cost_is_complete?: boolean; duration_secs: number; /** Immutable job scope still pending after all fallbacks. */ failed_ids?: string[] }
export interface ProgressEventBatchFailed { type: "batch_failed"; entry_id: string | null; error: string }
export interface ProgressEventFailed { type: "failed"; entry_id: string | null; error: string; /** Frozen job scope still pending; omitted for cancellation. */ failed_ids?: string[] }
export interface ProgressEventProviderSwitched {
  type: "provider_switched";
  provider_id: string;
  provider_name: string;
  remaining_pending: number;
}

// ─── API functions (Tauri IPC with HTTP fallback) ─────────────────────────

export const getFormats = (): Promise<PluginInfo[]> =>
  IS_TAURI ? tauriInvoke("get_formats") : request("/formats");

export interface FontPatchRequest {
  game_path: string; source_font: string; target_path: string;
  language: string; output_path: string; base_patch?: string; expected_database?: string;
}
export interface FontPatchResponse {
  output_path: string;
  report: { coverage: FontCoverageReport; limitations: string };
}
export const createFontPatch = (body: FontPatchRequest): Promise<FontPatchResponse> =>
  request("/patch/font", { method: "POST", body: JSON.stringify(body) });

export const getProviders = (): Promise<ProviderInfo[]> =>
  IS_TAURI ? tauriInvoke("get_providers") : request("/providers");

export const checkProviderHealth = async (id: string) => {
  const payload = await request<ProviderHealthPayload>(`/providers/${id}/health`, { method: "POST" });
  const result = normalizeProviderHealth(payload);
  addLog(result.ok ? "info" : "warning", result.message, result.rawMessage, "provider-health");
  return result;
};

export const openProject = (
  path: string,
  formatId?: string,
  preferSaved = false,
): Promise<ProjectOpenResponse> =>
  IS_TAURI
    ? tauriInvoke("open_project", projectOpenTauriArgs(path, formatId, preferSaved))
    : request("/project/open", {
        method: "POST",
        body: JSON.stringify(projectOpenHttpBody(path, formatId, preferSaved)),
      });

export const preflightProjectOpen = (
  gamePath: string,
  format?: string,
): Promise<ProjectOpenPreflight> =>
  IS_TAURI
    ? tauriInvoke("preflight_project_open", { gamePath, format })
    : request("/project/preflight", {
        method: "POST",
        body: JSON.stringify({ game_path: gamePath, format }),
      });

/** Take a saved project to a new version of its game, in the same folder or in another one. */
export const updateProject = (
  databasePath: string,
  gamePath: string,
  newGamePath: string,
  formatId: string,
): Promise<ProjectOpenResponse> =>
  IS_TAURI
    ? tauriInvoke("update_project", { databasePath, gamePath, newGamePath, formatId })
    : request("/project/update", {
        method: "POST",
        body: JSON.stringify({ database_path: databasePath, game_path: gamePath, new_game_path: newGamePath, format_id: formatId }),
      });

/** Locked revalidation; no fallback to extract when verification fails. */
export const resumeProject = (
  databasePath: string,
  gamePath: string,
  formatId: string,
): Promise<ProjectOpenResponse> =>
  IS_TAURI
    ? tauriInvoke("resume_project", { databasePath, gamePath, formatId })
    : request("/project/resume", {
        method: "POST",
        body: JSON.stringify({ database_path: databasePath, game_path: gamePath, format_id: formatId }),
      });

/** Reopen a .locust.db without extracting or merging (pivoted projects). */
export const openProjectDb = (
  databasePath: string,
  gamePath: string,
  formatId: string,
): Promise<ProjectOpenResponse> => {
  const args = pivotOpenDbTauriArgs({ databasePath, gamePath, formatId });
  return IS_TAURI
    ? tauriInvoke(PIVOT_OPEN_DB_TAURI_CMD, args)
    : request(PIVOT_OPEN_DB_HTTP_PATH, {
        method: "POST",
        body: JSON.stringify(pivotOpenDbHttpBody(args)),
      });
};

/** 404 means no project is open; resolve to null without logging an error. */
export const getCurrentProject = () =>
  request<ProjectInfo | null>("/project/current", undefined, 404);

export const getStrings = (filter: StringFilter): Promise<StringsResponse> =>
  IS_TAURI
    ? tauriInvoke("get_strings", { filter })
    : (() => {
        const params = new URLSearchParams();
        if (filter.status) params.set("status", filter.status);
        if (filter.file_path) params.set("file_path", filter.file_path);
        if (filter.tag) params.set("tag", filter.tag);
        if (filter.search) params.set("search", filter.search);
        if (filter.limit) params.set("limit", String(filter.limit));
        if (filter.offset) params.set("offset", String(filter.offset));
        return request<StringsResponse>(`/strings?${params}`);
      })();

/** Distinct file paths and tags for the open project (not the current page). */
export interface StringFacets {
  file_paths: string[];
  tags: string[];
}

export const getStringFacets = (): Promise<StringFacets> =>
  IS_TAURI ? tauriInvoke("get_string_facets") : request("/strings/facets");

export interface PivotResult {
  database_path: string;
  entries: number;
}

/** New project whose SOURCE is the current project's translations.
 * Omitted/false requireComplete retains legacy partial-pivot compatibility.
 */
export const runPivot = (outputPath: string, requireComplete?: boolean): Promise<PivotResult> =>
  IS_TAURI
    ? tauriInvoke("run_pivot", {
        outputPath,
        ...(requireComplete === undefined ? {} : { requireComplete }),
      })
    : request("/pivot", {
        method: "POST",
        body: JSON.stringify({
          output_path: outputPath,
          ...(requireComplete === undefined ? {} : { require_complete: requireComplete }),
        }),
      });

export const getString = (id: string) =>
  request<StringEntry>(`/strings/${encodeURIComponent(id)}`);

export interface StringRevision {
  id: number;
  entry_id: string;
  old_translation: string | null;
  new_translation: string | null;
  old_status: string | null;
  new_status: string | null;
  provider: string | null;
  changed_at: string;
}

export interface StringNeighbors {
  /** The row among the lines around it, in the order of its script. */
  entries: StringEntry[];
  /** Who says the lines that name a speaker, by row id. */
  speakers: Record<string, string>;
}

/** Neighbors use the embedded HTTP server in desktop mode too. */
export const getStringNeighbors = (id: string): Promise<StringNeighbors> =>
  request(`/strings/${encodeURIComponent(id)}/neighbors`);

/** History uses the embedded HTTP server in desktop mode too. */
export const getStringHistory = (id: string): Promise<StringRevision[]> =>
  request(`/strings/${encodeURIComponent(id)}/history`);

export const patchString = (id: string, data: Partial<Pick<StringEntry, "translation" | "status">> & { expected_translation?: string | null }): Promise<StringEntry> =>
  trackTranslationWrite<StringEntry>(() => IS_TAURI
    ? tauriInvoke("patch_string", { id, data })
    : request(`/strings/${encodeURIComponent(id)}`, { method: "PATCH", body: JSON.stringify(data) }),
    () => data.translation !== undefined);

export interface BatchPatchResult {
  requested: number;
  applied: number;
  skipped: number;
  conflicts: string[];
}

/** Bulk update translations in one transaction (search-replace). */
export const batchPatchStrings = (
  updates: { id: string; translation: string; expected_translation?: string | null }[],
  provider = "manual"
): Promise<BatchPatchResult> =>
  trackTranslationWrite<BatchPatchResult>(() => IS_TAURI
    ? tauriInvoke("batch_patch_strings", { data: { updates, provider } })
    : request("/strings/batch", {
        method: "POST",
        body: JSON.stringify({ updates, provider }),
      }), result => result.applied > 0);

export const getStats = (): Promise<ProjectStats> =>
  IS_TAURI ? tauriInvoke("get_stats") : request("/stats");

/** No IPC command: use the embedded server, as run history and memory do. */
export const getFileStats = (): Promise<FileStats[]> =>
  request<{ files: FileStats[] }>("/stats/files").then(response => response.files);

/** Speaker ownership guards are shared by the browser and embedded HTTP server. */
export const getSpeakers = (owner: SpeakerOwner, signal?: AbortSignal): Promise<SpeakerGroups> =>
  request(`/speakers?${new URLSearchParams({ ...owner })}`, { signal });

export const saveSpeakerNote = (payload: SpeakerOwner & { speaker_id: string; note: string }): Promise<{ speaker_id: string; note: string }> =>
  request("/speakers/note", { method: "PUT", body: JSON.stringify(payload) });

/** QA uses the embedded HTTP server in desktop mode too. */
export const getValidationIssues = (filter: ValidationIssueFilter = {}, signal?: AbortSignal): Promise<ValidationIssuesPage> => {
  const params = new URLSearchParams();
  if (filter.kind !== undefined) params.set("kind", filter.kind);
  if (filter.include_ignored !== undefined) params.set("include_ignored", String(filter.include_ignored));
  if (filter.offset !== undefined) params.set("offset", String(filter.offset));
  if (filter.limit !== undefined) params.set("limit", String(filter.limit));
  return request(`/validation/issues?${params}`, { signal });
};

export const getValidationSummary = (signal?: AbortSignal): Promise<ValidationSummary> =>
  request("/validation/summary", { signal });

export const setValidationIssueIgnored = (id: number, ignored: boolean): Promise<void> =>
  request(`/validation/issues/${id}`, { method: "PATCH", body: JSON.stringify({ ignored }) });

export const setValidationKindIgnored = (kind: string, ignored: boolean): Promise<void> =>
  request("/validation/issues", { method: "PATCH", body: JSON.stringify({ kind, ignored }) });

/** Embedded HTTP in desktop too; no translation IPC or background job. */
export const estimateTranslation = (
  params: Pick<TranslationStartParams, "provider_id" | "options">,
): Promise<TranslationEstimate> =>
  request("/translate/estimate", { method: "POST", body: JSON.stringify(params) });

export const startTranslation = (params: TranslationStartParams): Promise<{ job_id: string }> =>
  IS_TAURI
    ? tauriInvoke<string>("start_translation", { params }).then(job_id => ({ job_id }))
    : request("/translate/start", { method: "POST", body: JSON.stringify(params) });

export const cancelTranslation = (jobId: string): Promise<void> =>
  IS_TAURI
    ? tauriInvoke("cancel_translation", { jobId })
    : request(`/translate/cancel/${jobId}`, { method: "POST" });

export const inject = (params: InjectParams): Promise<MultiLangReport> =>
  (IS_TAURI
    ? tauriInvoke<MultiLangReport>("run_inject", { params })
    : request<MultiLangReport>("/inject", { method: "POST", body: JSON.stringify(params) }))
    .finally(refreshGameState);

/** The step of the injection or restore that is running. `total` is an estimate, or 0. */
export interface FileActivity { step: string; done: number; total: number; can_cancel: boolean; cancelling: boolean }
export const getFileActivity = (): Promise<FileActivity | null> => request("/file-activity", undefined, 404);
/** Stop the running injection before it changes the game. False when that is too late. */
export const cancelFileActivity = (): Promise<boolean> => request("/file-activity/cancel", { method: "POST" });

/** Register a language in RM multi-lang UI (Iavra / VisuMZ / Map choices). */
export interface RegisterLangParams {
  game_path: string;
  lang: string;
  label: string;
}

export interface RegisterLangReport {
  plugins_js: boolean;
  iavra_languages: boolean;
  visumz_options: boolean;
  maps_patched: string[];
  backups: string[];
  notes: string[];
}

export const registerLang = (params: RegisterLangParams): Promise<RegisterLangReport> =>
  IS_TAURI
    ? tauriInvoke("register_lang", { params })
    : request("/register-lang", { method: "POST", body: JSON.stringify(params) });

export const validate = async (): Promise<ValidationResponse> => {
  const checked = trackValidation();
  const report = await (IS_TAURI
    ? tauriInvoke<ValidationResponse>("run_validation")
    : request<ValidationResponse>("/validate", { method: "POST" }));
  await checked();
  return report;
};

export const getGlossary = (langPair: string): Promise<GlossaryEntry[]> =>
  IS_TAURI
    ? tauriInvoke("get_glossary", { langPair })
    : request(`/glossary?lang_pair=${encodeURIComponent(langPair)}`);

export const addGlossaryEntry = (entry: GlossaryEntry, expectedDatabase?: string, expectedEntry?: GlossaryEntry): Promise<void> =>
  IS_TAURI
    ? tauriInvoke("add_glossary_entry", {
      entry,
      ...(expectedDatabase === undefined ? {} : { expectedDatabase }),
      ...(expectedEntry === undefined ? {} : { expectedEntry }),
    })
    : request("/glossary", { method: "POST", body: JSON.stringify({ ...entry, expected_database: expectedDatabase, expected_entry: expectedEntry }) });

export const deleteGlossaryEntry = (term: string, langPair: string, expectedDatabase?: string) => {
  const expected = expectedDatabase === undefined ? "" : `&expected_database=${encodeURIComponent(expectedDatabase)}`;
  return request<void>(`/glossary/${encodeURIComponent(term)}?lang_pair=${encodeURIComponent(langPair)}${expected}`, { method: "DELETE" });
};

export interface ExportScope {
  file?: string;
  /** Omitted means all statuses; an empty list selects no strings. */
  status?: StringStatus[];
}

function exportQuery(lang: string, scope: ExportScope, sourceLang?: string, expectedDatabase?: string): string {
  const params = new URLSearchParams({ lang });
  if (sourceLang !== undefined) params.set("source_lang", sourceLang);
  if (expectedDatabase !== undefined) params.set("expected_database", expectedDatabase);
  if (scope.file !== undefined) params.set("file", scope.file);
  if (scope.status !== undefined) {
    if (scope.status.length === 0) params.set("status", "");
    else for (const status of scope.status) params.append("status", status);
  }
  return params.toString();
}

export const exportPo = (lang: string, scope: ExportScope = {}, expectedDatabase?: string) => requestText(`/export/po?${exportQuery(lang, scope, undefined, expectedDatabase)}`);
export const exportXliff = (lang: string, scope: ExportScope = {}, expectedDatabase?: string, sourceLang?: string) =>
  requestText(`/export/xliff?${exportQuery(lang, scope, sourceLang, expectedDatabase)}`);
export const exportTmx = (sourceLang: string, lang: string, scope: ExportScope = {}, expectedDatabase?: string) =>
  requestText(`/export/tmx?${exportQuery(lang, scope, sourceLang, expectedDatabase)}`);
export const getExportSourceLanguage = (lang: string) =>
  request<{ source_lang: string }>(`/export/source-language?${new URLSearchParams({ lang })}`);
export const importPo = (content: string, allowUndeclaredLanguage = false) =>
  trackTranslationWrite(() => request<ImportCounts>(`/import/po${allowUndeclaredLanguage ? "?allow_undeclared_language=true" : ""}`, {
    method: "POST",
    body: content,
    headers: { "Content-Type": "text/plain" },
  }), result => result.imported > 0);

export const importXliff = (content: string, allowUndeclaredLanguage = false) =>
  trackTranslationWrite(() => request<ImportCounts>(`/import/xliff${allowUndeclaredLanguage ? "?allow_undeclared_language=true" : ""}`, {
    method: "POST",
    body: content,
    headers: { "Content-Type": "text/plain" },
  }), result => result.imported > 0);

export type ExportFormat = "po" | "xliff" | "tmx";
export type ImportFormat = ExportFormat;

export interface ExportResult {
  path: string;
  format: string;
  lang: string;
  entries: number;
  bytes: number;
}

export interface ImportCounts {
  imported: number;
  skipped: number;
  stale_sources?: number;
  unknown_ids?: number;
}

export interface ImportResult extends ImportCounts {
  path: string;
  format: string;
}

export interface ImportReplacement {
  id: string;
  file: string;
  previous_text: string;
  previous_status: StringStatus;
  new_text: string;
}

export interface ImportPreview extends ImportCounts {
  fill: number;
  replace: number;
  unchanged: number;
  unknown_ids: number;
  kept_existing: number;
  stale_sources: number;
  unfinished: number;
  replacements: ImportReplacement[];
  truncated: boolean;
  plan_token: string;
  languages: {
    project: { source: string | null; target: string | null };
    declared: { source: string[]; target: string[]; source_required: boolean };
    warnings: {
      code: "undeclared" | "project_undeclared" | "region";
      side: "source" | "target";
      declared: string[];
      expected: string | null;
    }[];
    requires_confirmation: boolean;
  };
}

/** Preview is read-only. Native callers pass a path; browser callers pass catalog text. */
export function previewImportTranslations(
  format: ImportFormat,
  pathOrContent: string,
  keepExisting: boolean,
): Promise<ImportPreview> {
  return IS_TAURI
    ? tauriInvoke("preview_import_translations", { format, path: pathOrContent, keepExisting })
    : request(`/import/${format}/preview`, {
      method: "POST", body: JSON.stringify({ content: pathOrContent, keep_existing: keepExisting }),
    });
}

/** Apply only the plan returned for these exact inputs and the current affected rows. */
export function applyImportPreview(
  format: ImportFormat,
  pathOrContent: string,
  keepExisting: boolean,
  planToken: string,
  allowUndeclaredLanguage = false,
): Promise<ImportCounts> {
  return trackTranslationWrite(() => {
    if (IS_TAURI) {
      return tauriInvoke<ImportCounts>("apply_import_preview", {
        format, path: pathOrContent, keepExisting, planToken, allowUndeclaredLanguage,
      });
    }
    return request<ImportCounts>(`/import/${format}/apply`, {
      method: "POST",
      body: JSON.stringify({ content: pathOrContent, keep_existing: keepExisting, plan_token: planToken, allow_undeclared_language: allowUndeclaredLanguage }),
    });
  }, result => result.imported > 0);
}

/** Save translations to a PO, XLIFF or restricted TMX file.
 *  Tauri: writes via `export_translations` after the UI picks a path.
 *  Browser: fetches text and triggers a download (path ignored).
 */
export async function exportTranslations(
  format: ExportFormat,
  lang: string,
  path?: string,
  scope: ExportScope = {},
  sourceLang?: string,
  expectedDatabase?: string,
): Promise<ExportResult> {
  if (format === "tmx" && sourceLang === undefined) throw new ApiError("missing field `source_lang`");
  if (IS_TAURI) {
    if (!path) throw new Error("path required for Tauri export");
    return tauriInvoke<ExportResult>("export_translations", {
      format, lang, path, ...scope, ...(format === "po" || sourceLang === undefined ? {} : { sourceLang }),
      ...(expectedDatabase === undefined ? {} : { expectedDatabase }),
    });
  }
  const text = format === "po" ? await exportPo(lang, scope, expectedDatabase)
    : format === "tmx" ? await exportTmx(sourceLang!, lang, scope, expectedDatabase) : await exportXliff(lang, scope, expectedDatabase, sourceLang);
  const filename = path?.split(/[/\\]/).pop() || `translation_${lang}.${format}`;
  const blob = new Blob([text], {
    type: format === "po" ? "text/plain;charset=utf-8" : "application/xml;charset=utf-8",
  });
  const url = URL.createObjectURL(blob);
  const a = document.createElement("a");
  a.href = url;
  a.download = filename;
  a.click();
  URL.revokeObjectURL(url);
  return { path: filename, format, lang, entries: 0, bytes: text.length };
}

/** Compatibility import with the same language checks as preview/apply. */
export async function importTranslations(
  format: ImportFormat,
  pathOrContent: string,
  allowUndeclaredLanguage = false,
): Promise<ImportResult> {
  if (IS_TAURI) {
    return trackTranslationWrite(() => tauriInvoke<ImportResult>("import_translations", {
      format,
      path: pathOrContent,
      allowUndeclaredLanguage,
    }), result => result.imported > 0);
  }
  const content = pathOrContent;
  const res =
    format === "po" ? await importPo(content, allowUndeclaredLanguage)
      : format === "xliff" ? await importXliff(content, allowUndeclaredLanguage)
        : await trackTranslationWrite(() => request<ImportCounts>(`/import/tmx${allowUndeclaredLanguage ? "?allow_undeclared_language=true" : ""}`, {
          method: "POST", body: content, headers: { "Content-Type": "text/plain" },
        }), result => result.imported > 0);
  return {
    path: "(browser upload)",
    format,
    imported: res.imported,
    skipped: res.skipped ?? 0,
    stale_sources: res.stale_sources,
    unknown_ids: res.unknown_ids,
  };
}

// ─── Translation run history ─────────────────────────────────────────────

/** Mirrors core::database::TranslationRun (all ledger columns). */
export interface TranslationRun {
  id: number;
  started_at: string;
  duration_secs: number;
  /** Single provider or chain like "mock→deepl". */
  provider: string;
  source_lang: string;
  target_lang: string;
  strings_translated: number;
  tokens_used: number;
  input_tokens: number;
  output_tokens: number;
  /** Numeric cost is the known subtotal. Missing metadata is unknown. */
  cost_usd: number;
  cost_is_complete?: boolean;
}

/** Newest-first list of translation runs for the open project. */
export const getTranslationRuns = (): Promise<TranslationRun[]> =>
  request("/runs");

export const getConfig = (): Promise<AppConfig> =>
  IS_TAURI ? tauriInvoke("get_config") : request("/config");

export type ConfigUpdate = Omit<Partial<AppConfig>, "ui" | "load_warning" | "model_overrides"> & {
  ui?: Partial<AppConfig["ui"]>;
  model_overrides?: Record<string, Record<string, ModelPolicyPatch>>;
};
let configWriteTail: Promise<void> = Promise.resolve();
/** Keep rapid edits ordered even if the user switches settings sections. */
export const updateConfig = (partial: ConfigUpdate): Promise<AppConfig> => {
  const operation = configWriteTail.then(() => IS_TAURI
    ? tauriInvoke<AppConfig>("save_config", { partial })
    : request<AppConfig>("/config", { method: "PATCH", body: JSON.stringify(partial) }));
  configWriteTail = operation.then(() => {}, () => {});
  return operation;
};

/** Unfinished jobs on the backend; both runtimes ask the HTTP server. */
export interface ActiveJobs {
  translation: string | null;
  patches: string[];
  /** Injecting, restoring and the like have no job of their own. */
  project: boolean;
}

export const getActiveJobs = (): Promise<ActiveJobs> => request<ActiveJobs>("/jobs/active");

/** The desktop shell asks in this language before it closes on running work. */
export const setShellLanguage = (language: string): Promise<void> =>
  IS_TAURI ? tauriInvoke("set_shell_language", { language }) : Promise.resolve();

export const getBackups = (): Promise<BackupEntry[]> =>
  IS_TAURI ? tauriInvoke("get_backups") : request("/backups");

/** Includes per-backup manifest diagnostics without changing the legacy array API. */
export const getBackupsReport = (): Promise<BackupListing> =>
  IS_TAURI ? tauriInvoke("get_backups", { report: true }) : request("/backups?report=true");

/** Read-only, locked preview through the same HTTP transport in both runtimes. */
export const previewBackupRestore = (id: string): Promise<BackupRestoreReport> =>
  request<BackupRestoreReport>(`/backups/${encodeURIComponent(id)}/restore?dry_run=true`, { method: "POST" });

/** Both browser and desktop restore through the HTTP server. */
export const restoreBackup = (id: string): Promise<BackupRestoreReport> =>
  request<BackupRestoreReport>(`/backups/${encodeURIComponent(id)}/restore`, { method: "POST" }).finally(refreshGameState);

/** Delete a backup by id (HTTP DELETE — uses baseUrl for Tauri port). */
export const deleteBackup = (id: string, confirmUnverified = false): Promise<void> =>
  request<void>(`/backups/${encodeURIComponent(id)}${confirmUnverified ? "?confirm_unverified=true" : ""}`, { method: "DELETE" });

// ─── Patch apply / rollback (HTTP — server embeds the core engine) ────────

export interface PatchPathsParams {
  game_path: string;
  zip_path?: string;
  /** https URL of a patch zip — server downloads then applies/verifies. */
  zip_url?: string;
  force?: boolean;
  confirm_legacy?: boolean;
  dry_run?: boolean;
}

export interface PatchVerifyResult {
  outcome: string;
  tier: string | null;
  replaced: string[];
  added: string[];
  conflicts: string[];
  backup_compromised: boolean;
  messages: string[];
  manifest: any;
}

export interface PatchApplyResult {
  patch_id: string;
  patch_version: string;
  replaced: number;
  added: number;
  forced: boolean;
  baseline: string;
  dry_run: boolean;
  user_edits_overwritten: string[];
  messages: string[];
}

export interface PatchRollbackResult {
  /** Optional for compatibility with older servers. */
  dry_run?: boolean;
  restored: number;
  deleted: number;
  baseline: string | null;
  messages: string[];
  aborted_edited: string[];
  torn_deleted: string[];
}

export interface AppliedInjection {
  transaction_id: string;
  mode: "direct" | "add" | null;
  language: string | null;
  applied_at: string | null;
  changed_files: number;
}

export interface PatchStatusResult {
  /** Optional for compatibility with older servers; ZIP status keeps its meaning. */
  injections?: AppliedInjection[];
  injection_pending?: boolean;
  /** A patch job that writes to this game now. Its journal reads as "interrupted". */
  active_job?: string;
  status: "not_patched" | "patched" | "interrupted" | "unknown";
  patch_id?: string;
  patch_version?: string;
  engine?: string;
  language?: string;
  baseline?: string;
  forced?: boolean;
  applied_at?: string;
  replaced?: number;
  added?: number;
  state?: string;
  /** Files of the installed patch that are no longer what it installed. */
  drift?: { changed: string[]; missing: string[] };
}

export const patchVerify = (params: PatchPathsParams): Promise<PatchVerifyResult> =>
  request("/patch/verify", { method: "POST", body: JSON.stringify(params) });

export interface PatchApplyJobStart {
  job_id: string;
}

export interface PatchProgressEvent {
  type: "progress";
  current: number;
  total: number;
  path: string;
  phase: string;
}

export interface PatchDoneEvent {
  type: "done";
  report: PatchApplyResult;
}

export interface PatchErrorEvent {
  type: "error";
  message: string;
}

/** Starts an apply job (202 + job_id). Progress arrives on the patch WebSocket. */
export const patchApply = (params: PatchPathsParams): Promise<PatchApplyJobStart> =>
  request("/patch/apply", { method: "POST", body: JSON.stringify(params) });

export const cancelPatchApply = (jobId: string): Promise<void> =>
  request(`/patch/cancel/${jobId}`, { method: "POST" });

export const patchRollback = (params: PatchPathsParams): Promise<PatchRollbackResult> =>
  request("/patch/rollback", { method: "POST", body: JSON.stringify(params) });

export const patchStatus = (params: Pick<PatchPathsParams, "game_path">): Promise<PatchStatusResult> =>
  request("/patch/status", { method: "POST", body: JSON.stringify(params) });

export type PatchCompression = "default" | "fast" | "store";

let patchCompressionPreference: PatchCompression | undefined;

/** User's opt-in pack preference; a fresh profile keeps the original writer. */
export function getPatchCompression(): PatchCompression {
  if (patchCompressionPreference !== undefined) return patchCompressionPreference;
  try {
    const saved = localStorage.getItem("locust.patch.compression");
    if (saved === "fast" || saved === "store") return patchCompressionPreference = saved;
  } catch { /* Storage is optional. */ }
  return patchCompressionPreference = "default";
}

export function setPatchCompression(compression: PatchCompression): void {
  patchCompressionPreference = compression;
  try { localStorage.setItem("locust.patch.compression", compression); }
  catch { /* Keep the selection for this session when storage is unavailable. */ }
}

export interface PatchPackParams {
  compression?: PatchCompression;
  rj_code?: string;
  store_ids?: string[];
  game_version?: string;
  detect_id?: boolean;
  entry_path?: string;
  game_path: string;
  output_path: string;
  /** At most one language; empty = auto when a single recording exists. */
  languages?: string[];
  /** Require pristine hashes (.locust/backup or pristine_path). */
  pristine?: boolean;
  pristine_path?: string;
  /** Exact backup returned by Direct injection; verified before packing. */
  pristine_backup_id?: string;
}

export interface PatchPackResult {
  game: {
    store_ids: Record<string, string>;
    game_version: string | null;
    fingerprint_count: number;
  } | null;
  entry_path?: string;
  output_path: string;
  recording_lang: string | null;
  recorded_root: string;
  files_packed: number;
  translated_strings: number;
  size_bytes: number;
  patch_id: string;
  patch_version: string;
  engine: string;
  language: string;
  tier: string;
  messages: string[];
}

export const patchPack = (params: PatchPackParams): Promise<PatchPackResult> =>
  request("/patch/pack", {
    method: "POST",
    body: JSON.stringify({ ...params, compression: params.compression ?? getPatchCompression() }),
  });

export const patchIdentity = (gamePath: string): Promise<{ detected_dlsite_code: string | null }> =>
  request(`/patch/identity?${new URLSearchParams({ game_path: gamePath })}`);

export interface PatchRecordings {
  roots?: Record<string, string>;
  languages: Array<string | null>;
  pristine_languages?: Array<string | null>;
}

// Patch operations use the shared embedded HTTP backend in desktop mode too.
export const getPatchRecordings = (): Promise<PatchRecordings> =>
  request("/patch/recordings");

// ─── Translation Memory ──────────────────────────────────────────────────

export interface MemoryEntry {
  source_hash: string;
  lang_pair: string;
  source: string;
  translation: string;
  uses: number;
  last_used: string;
}

export interface MemorySuggestion {
  source: string;
  translation: string;
  score: number;
  origin: "project" | "global";
  uses: number;
}

/** Suggestions use embedded HTTP in desktop mode, just like string history. */
export const getMemorySuggestions = (entryId: string, langPair: string, signal?: AbortSignal): Promise<{ suggestions: MemorySuggestion[] }> => {
  const params = new URLSearchParams({ entry_id: entryId, lang_pair: langPair });
  return request(`/memory/suggestions?${params}`, { signal });
};

export interface MemoryListResponse {
  entries: MemoryEntry[];
  total: number;
  limit: number;
  offset: number;
}

export interface MemoryFilter {
  search?: string;
  lang_pair?: string;
  limit?: number;
  offset?: number;
}

export const getTranslationMemoryStats = (signal?: AbortSignal): Promise<{ project_entries: number; global_entries: number; degraded?: { path: string; reason: string } | null }> =>
  request("/memory/stats", { signal });

export const getTranslationMemoryLangPairs = (signal?: AbortSignal): Promise<string[]> =>
  request("/memory/lang-pairs", { signal });

/** Entries and mutations belong to the open project, like the engine's cache. */
export const getTranslationMemory = (filter: MemoryFilter, signal?: AbortSignal): Promise<MemoryListResponse> => {
  const params = new URLSearchParams();
  if (filter.search) params.set("search", filter.search);
  if (filter.lang_pair) params.set("lang_pair", filter.lang_pair);
  if (filter.limit) params.set("limit", String(filter.limit));
  if (filter.offset) params.set("offset", String(filter.offset));
  return request(`/memory?${params}`, { signal });
};

export const deleteTranslationMemoryEntry = (hash: string, langPair: string): Promise<void> =>
  request(`/memory/${encodeURIComponent(hash)}/${encodeURIComponent(langPair)}`, { method: "DELETE" });

export const clearTranslationMemory = (): Promise<void> =>
  request("/memory", { method: "DELETE" });

export type WsChannel = "translate" | "patch";

/** WebSocket URL for a translation or patch-apply job. */
export async function getWsUrl(
  jobId: string,
  channel: WsChannel = "translate",
): Promise<string> {
  await baseUrl(); // ensure _serverPort is resolved
  const port = IS_TAURI ? _serverPort : 7842;
  const path =
    channel === "patch"
      ? `/api/patch/ws/${jobId}`
      : `/api/translate/ws/${jobId}`;
  return `ws://localhost:${port}${path}`;
}

// ─── xAI device-code auth (grok-sub) ─────────────────────────────────────

export interface XaiAuthStartResult {
  handle: string;
  user_code: string;
  verification_uri: string;
  expires_in_secs: number;
}

export type XaiAuthPollStatus = "pending" | "complete" | "denied" | "expired";

export interface XaiAuthPollResult {
  status: XaiAuthPollStatus;
}

export const xaiAuthStart = (): Promise<XaiAuthStartResult> =>
  IS_TAURI
    ? tauriInvoke("xai_auth_start")
    : request("/auth/xai/start", { method: "POST" });

export const xaiAuthPoll = (handle: string): Promise<XaiAuthPollResult> =>
  IS_TAURI
    ? tauriInvoke("xai_auth_poll", { handle })
    : request("/auth/xai/poll", {
        method: "POST",
        body: JSON.stringify({ handle }),
      });
