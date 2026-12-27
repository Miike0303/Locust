import { create } from "zustand";
import {
  cancelFileActivity, cancelTranslation, getConfig, getCurrentProject, getProviders, getStrings, getTranslationRuns, getInjectionStatus, getPatchRecordings, getStats, inject,
  openProjectDb, patchPack, patchStatus, patchVerify, runPivot, startTranslation, validate, validationKindLabel,
  type ProjectInfo, type ProgressEventCompleted,
} from "../lib/api";
import { ApiError, isGameRefusal } from "../lib/apiError";
import {
  canResumeFastWorkflow, createFastWorkflowReceipt, readFastWorkflowReceipt,
  hasUncertainWorkflowWrite, runFastWorkflow, writeFastWorkflowReceipt,
  type FastWorkflowAdapter, type FastWorkflowContentRevision, type FastWorkflowContext, type FastWorkflowOptions,
  type FastWorkflowReceipt, type FastWorkflowStageId, type FastWorkflowStageResult,
} from "../lib/fastWorkflow";
import { availableInjectModes } from "../lib/injectModes";
import { classifyInjectReport } from "../lib/injectOutcome";
import { openProjectTransition } from "../lib/openProjectFlow";
import { pivotDatabasePath, projectInfoAfterPivotOpen } from "../lib/pivot";
import { otherTranslationTarget } from "../lib/projectTarget";
import { openValidation, qaIsAdvisoryKind } from "../lib/qaDashboard";
import { draftProjectKey } from "../lib/projectScope";
import { invalidateProjectData, queryClient } from "../lib/queryClient";
import { saveProjectLanguages } from "../lib/translationDefaults";
import { subscribeToJob } from "../lib/ws";
import { useEditorStore } from "./editorStore";
import { useProjectStore } from "./projectStore";
import { useQueueStore } from "./queueStore";

/** The injection writes texts with these issues; it refuses the others, also when the user ignored them. */
const writableIssue = (kind: string) => qaIsAdvisoryKind(kind) || ["ExceedsCharLimit", "EmptyTranslation", "EngineCode"].includes(kind);

interface FastWorkflowStore {
  receipt: FastWorkflowReceipt | null;
  isRunning: boolean;
  cancelRequested: boolean;
  error: string | null;
  load: (project: ProjectInfo) => void;
  start: (project: ProjectInfo, options: FastWorkflowOptions, fresh?: boolean) => Promise<void>;
  cancel: () => void;
}

const SUBSCRIPTION_PROVIDERS = ["grok-sub", "antigravity"];

let activeController: AbortController | null = null;

const failure = (key: string): Error => new Error(`fastWorkflow.${key}`);
const abortError = (): Error => Object.assign(new Error("fastWorkflow.cancelled"), { name: "AbortError" });
const stageResult = (receipt: FastWorkflowReceipt, id: FastWorkflowStageId) =>
  receipt.stages.find(stage => stage.id === id)?.result;
/** The backend answers with both spellings of a Windows path, plain and \\?\. */
const plainPath = (path: string): string =>
  path.replace(/\\/g, "/").replace(/^\/\/\?\/UNC\//i, "//").replace(/^\/\/\?\//, "").replace(/\/$/, "");
const samePath = (a: string, b: string): boolean => plainPath(a) === plainPath(b);

/** Every request rechecks the current identity, including after awaited reads. */
function assertScope(receipt: FastWorkflowReceipt): ProjectInfo {
  const state = useProjectStore.getState();
  if (!state.project || state.projectTransitionInProgress ||
    state.confirmedOpenProjectKey !== draftProjectKey(state.project) ||
    !canResumeFastWorkflow(receipt, draftProjectKey(state.project), receipt.options)) {
    throw failure("projectChanged");
  }
  return state.project;
}

function assertNotCancelled(context: FastWorkflowContext): void {
  if (context.signal.aborted) throw abortError();
}

/** A saved pivot is reopened by database path; extraction is never repeated. */
async function prepareProject(
  stage: FastWorkflowStageId, receipt: FastWorkflowReceipt, context: FastWorkflowContext,
): Promise<void> {
  const current = assertScope(receipt);
  const pivot = stageResult(receipt, "pivot");
  const needsPivot = receipt.options.englishPivot && stage !== "translate" &&
    (stage !== "pivot" || !!pivot?.pivotDatabasePath);
  const expected = needsPivot ? pivot?.project : receipt.project;
  if (!expected) throw failure("projectChanged");
  if (draftProjectKey(current) === draftProjectKey(expected)) return;
  // A pivot stage that saved its DB before closing is handled by its executor.
  assertNotCancelled(context);
  if (!expected.database_path) throw failure("projectChanged");
  const opened = await openProjectTransition(() => openProjectDb(
    expected.database_path!, receipt.project.path, receipt.project.format_id,
  ));
  const project = projectInfoAfterPivotOpen(receipt.project, opened);
  if (!samePath(project.database_path ?? "", expected.database_path)) throw failure("projectChanged");
  useProjectStore.getState().setProject(project);
}

async function proveTranslationComplete(receipt: FastWorkflowReceipt): Promise<void> {
  assertScope(receipt);
  const stats = await getStats();
  assertScope(receipt);
  if (stats.pending !== 0 || stats.error !== 0 || stats.total < 1) throw failure("failedTranslation");
}

// Compatibility fallback for backends without a content revision. Retain only
// row fingerprints, never translated text in localStorage. Two independent
// 32-bit accumulators detect accidental changes.
function fingerprint(value: string): string {
  let a = 2166136261;
  let b = 5381;
  for (let i = 0; i < value.length; i++) {
    a = Math.imul(a ^ value.charCodeAt(i), 16777619);
    b = Math.imul(b, 33) ^ value.charCodeAt(i);
  }
  return [a, b].map(n => (n >>> 0).toString(16).padStart(8, "0")).join("");
}

function canonicalJson(value: unknown): string {
  return JSON.stringify(value, (_key, item) => item && typeof item === "object" && !Array.isArray(item)
    ? Object.fromEntries(Object.keys(item).sort().map(key => [key, item[key]])) : item);
}

async function readContentRevision(receipt: FastWorkflowReceipt): Promise<FastWorkflowContentRevision> {
  const projectKey = draftProjectKey(assertScope(receipt));
  const current = await getCurrentProject();
  assertScope(receipt);
  const actualKey = current ? draftProjectKey(current) : "";
  // Return the changed identity so the runner can invalidate before blocking.
  if (actualKey !== projectKey) return { projectKey: actualKey, fingerprint: "database-changed" };
  const stats = await getStats();
  assertScope(receipt);
  if (!Number.isSafeInteger(stats.total) || stats.total < 0) throw failure("contentChanged");
  let contentFingerprint: string;
  if (typeof stats.content_epoch === "string" && stats.content_epoch.length > 0 &&
    typeof stats.content_revision === "number" && Number.isSafeInteger(stats.content_revision) && stats.content_revision >= 0) {
    contentFingerprint = `db-v1:${canonicalJson([stats.content_epoch, stats.content_revision])}`;
  } else {
    // Older servers (or revisions outside JS's exact integer range) still use
    // the complete row/run fingerprint rather than risk reusing stale work.
    const rows = new Map<string, string>();
    let offset = 0;
    do {
      const page = await getStrings({ offset, limit: 500 });
      assertScope(receipt);
      if (page.total !== stats.total || page.offset !== offset || !page.entries.length && offset < stats.total) throw failure("contentChanged");
      for (const entry of page.entries) {
        if (rows.has(entry.id)) throw failure("contentChanged");
        rows.set(entry.id, fingerprint(canonicalJson(entry)));
      }
      offset += page.entries.length;
      if (offset > stats.total) throw failure("contentChanged");
    } while (offset < stats.total);
    const runs = await getTranslationRuns();
    assertScope(receipt);
    contentFingerprint = `rows-v1:${fingerprint(canonicalJson([
      stats, [...rows].sort(([a], [b]) => a.localeCompare(b)), [...runs].sort((a, b) => a.id - b.id),
    ]))}`;
  }
  const after = await getStats();
  assertScope(receipt);
  const finalProject = await getCurrentProject();
  assertScope(receipt);
  if (!finalProject || draftProjectKey(finalProject) !== projectKey || canonicalJson(stats) !== canonicalJson(after)) throw failure("contentChanged");
  return { projectKey, fingerprint: contentFingerprint };
}

/**
 * What the jobs of this workflow cost in the open project, also those that failed
 * or were cancelled. Of a request that was cut off only the known part counts:
 * the user chose to go on after it.
 */
async function spentInProject(receipt: FastWorkflowReceipt): Promise<number> {
  const runs = await getTranslationRuns();
  assertScope(receipt);
  return runs.filter(run => Date.parse(run.started_at) >= receipt.createdAt)
    .reduce((sum, run) => sum + run.cost_usd, 0);
}

async function translateStage(
  id: "translate" | "translateTarget", receipt: FastWorkflowReceipt, context: FastWorkflowContext,
): Promise<FastWorkflowStageResult> {
  const saved = stageResult(receipt, id);
  if (saved?.providerCompleted) {
    await proveTranslationComplete(receipt);
    return saved;
  }
  assertNotCancelled(context);
  const ownerProjectKey = draftProjectKey(assertScope(receipt));
  let jobId = saved?.jobId;
  if (!jobId) {
    const [config, providers] = await Promise.all([getConfig(), getProviders()]);
    // The English step already spent part of the limit.
    const english = id === "translateTarget" ? stageResult(receipt, "translate") : undefined;
    // A limit makes the requests run one by one, for nothing with a free provider,
    // and it stops one without a price per request, such as a subscription.
    const { providerId } = receipt.options;
    const free = SUBSCRIPTION_PROVIDERS.includes(providerId) || providers.find(provider => provider.id === providerId)?.is_free;
    const limit = free ? null : config.default_cost_limit ?? null;
    if (limit !== null && (saved?.spendUnknown || english && english.spentUsd === undefined)) throw failure("spendUnknown");
    const spent = limit === null ? 0 : (english?.spentUsd ?? 0) + await spentInProject(receipt);
    assertNotCancelled(context);
    assertScope(receipt);
    const source = id === "translateTarget" ? "en" : receipt.options.sourceLang;
    const target = id === "translate" && receipt.options.englishPivot ? "en" : receipt.options.targetLang;
    // With every row done in another language the job would finish at once, and
    // its texts would be packed as `target`.
    if (await otherTranslationTarget(ownerProjectKey, target)) throw failure(target === receipt.options.targetLang ? "otherLanguage" : "otherLanguagePivot");
    assertNotCancelled(context);
    saveProjectLanguages(draftProjectKey(assertScope(receipt)), { source, target });
    const job = await startTranslation({
      provider_id: receipt.options.providerId,
      options: {
        source_lang: source,
        target_lang: target,
        cost_limit_usd: limit === null ? null : Math.max(0, limit - spent), game_context: null, use_glossary: true,
        use_memory: true, skip_approved: true,
      },
    });
    jobId = job.job_id;
    // Keep this ID even if the stream disappears or the app closes.
    try { context.checkpoint({ jobId, providerCompleted: false }); }
    catch (error) {
      // The provider already owns this ID, even when persistence fails.
      await cancelTranslation(jobId).catch(() => {});
      throw error;
    }
  }
  const ownedJobId = jobId;
  const startedAt = Date.now();
  let completed: ProgressEventCompleted;
  try {
    completed = await new Promise<ProgressEventCompleted>((resolve, reject) => {
      let settled = false;
      let close = () => {};
      const finish = (action: () => void) => {
        if (settled) return;
        settled = true;
        context.signal.removeEventListener("abort", cancel);
        close();
        action();
      };
      const cancel = () => {
        // Cancellation is a request, not proof the provider stopped. Keep the
        // subscription until its terminal frame, or preserve the ID on loss.
        // This endpoint targets the captured job ID, independent of whichever
        // project may now be open. It cannot cancel another project's job.
        void cancelTranslation(ownedJobId).catch(() => {
          finish(() => reject(failure("reconcileBlocked")));
        });
      };
      close = subscribeToJob(ownedJobId, {
        onStarted: event => { if (!settled) context.onProgress({ completed: 0, total: event.total }); },
        onBatchCompleted: event => {
          if (settled) return;
          const elapsed = Math.max(0, Date.now() - startedAt) / 1000;
          context.onProgress({
            completed: event.completed, total: event.total,
            etaSeconds: event.completed > 0 ? elapsed / event.completed * Math.max(0, event.total - event.completed) : undefined,
          });
        },
        onCompleted: event => finish(() => resolve(event)),
        onFailed: event => finish(() => {
          // A terminal failure authorizes a later pending-only provider retry.
          // A job that the server no longer knows recorded its rows, but not its cost.
          const lost = event.error === "job not found" ? { spendUnknown: true } : {};
          try { context.checkpoint({ jobId: undefined, providerCompleted: false, ...lost }); }
          catch (error) { reject(error); return; }
          reject(context.signal.aborted ? abortError() : event.error ? new Error(event.error) : failure("failedTranslation"));
        }),
        onClosed: () => finish(() => reject(failure("reconcileBlocked"))),
      }, "translate", ownerProjectKey);
      context.signal.addEventListener("abort", cancel, { once: true });
      if (context.signal.aborted) cancel();
    });
  } catch (error) {
    // A server restart may discard the old job while its completed rows remain.
    // Only database proof can recover that outcome without another provider run.
    if (!context.signal.aborted) {
      try {
        await proveTranslationComplete(receipt);
        context.checkpoint({ providerCompleted: true });
        return { jobId: ownedJobId, providerCompleted: true };
      } catch { /* Preserve uncertain job evidence for a subsequent resume. */ }
    }
    throw error;
  }
  if (completed.remaining !== undefined && completed.remaining !== 0) {
    context.checkpoint({ jobId: undefined, providerCompleted: false });
    throw context.signal.aborted ? abortError() : failure("failedTranslation");
  }
  let spentUsd = completed.cost_is_complete === false || saved?.spendUnknown ? undefined : completed.total_cost;
  if (spentUsd !== undefined && id === "translate" && receipt.options.englishPivot) {
    const { total_cost } = completed;
    spentUsd = await spentInProject(receipt).then(spent => Math.max(spent, total_cost), () => undefined);
  }
  context.checkpoint({ providerCompleted: true, spentUsd });
  await proveTranslationComplete(receipt);
  context.onProgress({ completed: completed.total_translated, total: completed.total_translated, etaSeconds: 0 });
  return { jobId: ownedJobId, providerCompleted: true, spentUsd };
}

async function recordingOf(receipt: FastWorkflowReceipt): Promise<{ root: string; originals: boolean }> {
  assertScope(receipt);
  const recordings = await getPatchRecordings();
  assertScope(receipt);
  const root = recordings.roots?.[receipt.options.targetLang];
  if (!recordings.languages.includes(receipt.options.targetLang) || !root) throw failure("reconcileBlocked");
  return { root, originals: !!recordings.pristine_languages?.includes(receipt.options.targetLang) };
}

/** Adapts the pure stage runner to the existing desktop HTTP/Tauri endpoints. */
export const fastWorkflowAdapter: FastWorkflowAdapter = {
  async getRevision(stage, receipt, context) {
    await prepareProject(stage, receipt, context);
    assertNotCancelled(context);
    return readContentRevision(receipt);
  },
  async execute(stage, receipt, context) {
    await prepareProject(stage, receipt, context);
    assertNotCancelled(context);
    assertScope(receipt);
    const options = receipt.options;
    if (stage === "translate" || stage === "translateTarget") return translateStage(stage, receipt, context);
    if (stage === "pivot") {
      let databasePath = stageResult(receipt, "pivot")?.pivotDatabasePath;
      if (!databasePath) {
        const pivot = await runPivot(pivotDatabasePath(options.pivotOutputPath), true);
        databasePath = pivot.database_path;
        context.checkpoint({
          pivotDatabasePath: databasePath,
          project: { ...receipt.project, database_path: databasePath },
        });
      }
      // Finish this noncancellable stage even if Cancel was pressed during pivot.
      assertScope(receipt);
      const opened = await openProjectTransition(() => openProjectDb(
        databasePath, receipt.project.path, receipt.project.format_id,
      ));
      const project = projectInfoAfterPivotOpen(receipt.project, opened);
      useProjectStore.getState().setProject(project);
      context.checkpoint({ pivotDatabasePath: databasePath, project });
      return { pivotDatabasePath: databasePath, project };
    }
    if (stage === "validate") {
      const contentRevision = await readContentRevision(receipt);
      if (contentRevision.projectKey !== draftProjectKey(assertScope(receipt))) throw failure("projectChanged");
      await proveTranslationComplete(receipt);
      const report = await validate();
      assertScope(receipt);
      // An issue that the user ignored does not count. But ignoring a text that the
      // injection cannot write does not change that.
      const { issues: found, ignored } = report.validation;
      const validation = openValidation({
        ...report.validation,
        ignored: ignored?.filter(position => writableIssue(validationKindLabel(found[position].kind))),
      });
      const textIssues = validation.issues_found;
      const counts = Object.entries(validation.by_kind);
      if (!Number.isSafeInteger(textIssues) || textIssues < 0 ||
        counts.some(([, count]) => !Number.isSafeInteger(count) || count < 0)) throw failure("validationFailed");
      const fontIssues = (report.font_issues?.length ?? 0) + report.fonts.filter(font => !font.has_full_coverage).length;
      const issues = textIssues + fontIssues;
      context.checkpoint({ validationIssues: issues });
      const advisory = counts.reduce((sum, [kind, count]) => sum + (qaIsAdvisoryKind(kind) ? count : 0), 0);
      // Only the existing advisory kinds can pass. Unknown/missing kinds and
      // inconsistent summary counts retain their blocking interpretation.
      if (fontIssues > 0 || advisory > textIssues || counts.reduce((sum, [, count]) => sum + count, 0) > textIssues ||
        textIssues - advisory > 0 || counts.some(([kind, count]) => count > 0 && !qaIsAdvisoryKind(kind)) ||
        validation.issues.some(issue => !qaIsAdvisoryKind(validationKindLabel(issue.kind)))) {
        throw failure("validationFailed");
      }
      const after = await readContentRevision(receipt);
      if (after.projectKey !== contentRevision.projectKey || after.fingerprint !== contentRevision.fingerprint) throw failure("contentChanged");
      return { validationIssues: issues, contentRevision };
    }
    if (stage === "inject") {
      context.checkpoint({ writeStarted: false });
      const before = await getInjectionStatus(receipt.project.path);
      assertScope(receipt);
      if (before.pending || !before.applied) throw failure("reconcileBlocked");
      const injectionIds = before.applied.map(item => item.transaction_id);
      context.checkpoint({ injectionIds });
      assertNotCancelled(context);
      assertScope(receipt);
      const isCopy = options.injectMode === "replace";
      // A copy never replaces a folder, so a second try cannot damage the first one.
      context.checkpoint({ writeStarted: !isCopy });
      // The backend undoes an injection that fails. If one is still running, it refuses another.
      const unlockUntouchedGame = async () => {
        const { pending, applied } = await getInjectionStatus(receipt.project.path);
        if (!pending && applied?.every(item => injectionIds.includes(item.transaction_id))) context.checkpoint({ writeStarted: false });
      };
      let ended = false;
      const cancelInjection = async () => {
        // It may not have begun yet. Too late, it goes on and its result counts.
        while (!ended && !(await cancelFileActivity().catch(() => true))) {
          await new Promise(resolve => setTimeout(resolve, 500));
        }
      };
      context.signal.addEventListener("abort", cancelInjection, { once: true });
      const report = await inject({
        project_path: receipt.project.path, format_id: receipt.project.format_id,
        mode: options.injectMode === "direct" ? undefined : options.injectMode,
        direct: options.injectMode === "direct", languages: [options.targetLang],
        ...(isCopy ? { output_dir: options.outputDir.trim() || undefined, require_binary_slot_fit: true } : {}),
      }).catch(async (error: unknown) => {
        const cancelled = error instanceof ApiError && error.key === "api.error.injectionCancelled";
        if (cancelled || isGameRefusal(error)) context.checkpoint({ writeStarted: false });
        else await unlockUntouchedGame().catch(() => {});
        throw error;
      }).finally(() => {
        ended = true;
        context.signal.removeEventListener("abort", cancelInjection);
      });
      const backupId = report.pristine_backup_id ?? report.backup_id;
      const reportedRoot = report.injected_roots?.[options.targetLang];
      // Preserve the response before optional postflight reads can fail.
      context.checkpoint({ backupId, injectedRoot: reportedRoot });
      const outcome = classifyInjectReport(report);
      const refused = report.languages_failed?.[0];
      if (refused && isGameRefusal(new ApiError(refused[1]))) context.checkpoint({ writeStarted: false });
      else if (outcome !== "success") await unlockUntouchedGame().catch(() => {});
      if (refused && !report.languages_processed.length) throw new Error(refused[1]);
      // "unchanged": the game already has every text, from an earlier injection.
      if (outcome !== "success" && outcome !== "unchanged") throw failure("injectionFailed");
      const { root } = await recordingOf(receipt);
      if (!samePath(reportedRoot ?? before.game_root, root)) throw failure("reconcileBlocked");
      return { injectedRoot: root, backupId };
    }
    context.checkpoint({ writeStarted: false });
    const { root, originals } = await recordingOf(receipt);
    const injection = stageResult(receipt, "inject");
    if (!injection?.injectedRoot || !samePath(root, injection.injectedRoot)) throw failure("reconcileBlocked");
    assertNotCancelled(context);
    assertScope(receipt);
    context.checkpoint({ outputPath: options.patchOutputPath, writeStarted: true });
    const report = await patchPack({
      game_path: root, output_path: options.patchOutputPath, languages: [options.targetLang],
      compression: options.compression,
      ...(options.injectMode === "direct" && injection.backupId
        ? { pristine: true, pristine_backup_id: injection.backupId }
        // Without the hashes of the originals a clean game refuses the patch.
        : originals ? { pristine: true } : {}),
    }).catch((error: unknown) => {
      // It only reads the game, and the file gets its name when it is complete.
      context.checkpoint({ writeStarted: false });
      throw error;
    });
    context.checkpoint({ outputPath: report.output_path, patchId: report.patch_id });
    assertScope(receipt);
    if (report.files_packed < 1 || report.language !== options.targetLang ||
      report.size_bytes < 1 || !report.patch_id || !samePath(report.output_path, options.patchOutputPath) ||
      report.engine !== receipt.project.format_id || !samePath(report.recorded_root, root)) throw failure("packingFailed");
    return { outputPath: report.output_path, patchId: report.patch_id };
  },

  async reconcile(stage, receipt, context) {
    await prepareProject(stage, receipt, context);
    const saved = stageResult(receipt, stage);
    // Explicit preflight intent proves that this executor never dispatched a write.
    if (saved?.writeStarted === false) return { outcome: "retry" };
    const retryInjection = async () => {
      // The runner compares the texts with the checked ones only when no write was sent.
      const { fingerprint } = await readContentRevision(receipt);
      if (stageResult(receipt, "validate")?.contentRevision?.fingerprint === fingerprint) return { outcome: "retry" as const };
      context.checkpoint({ writeStarted: false });
      throw failure("contentChanged");
    };
    // A copy that exists is refused, never replaced.
    if (stage === "inject" && receipt.options.injectMode === "replace") return retryInjection();
    const root = stage === "pack" ? stageResult(receipt, "inject")?.injectedRoot : receipt.project.path;
    if (!root) return { outcome: "blocked" };
    assertScope(receipt);
    const injectionStatus = await getInjectionStatus(root);
    assertScope(receipt);
    const status = await patchStatus({ game_path: root });
    assertScope(receipt);
    if (injectionStatus.pending || status.injection_pending || status.status === "interrupted" || status.status === "unknown") {
      return { outcome: "blocked" };
    }
    if (stage === "inject") {
      if (!saved?.injectionIds || !injectionStatus.applied) return { outcome: "blocked" };
      const fresh = injectionStatus.applied.filter(item => !saved.injectionIds!.includes(item.transaction_id));
      // It was undone, or it had nothing to change.
      if (!fresh.length) return retryInjection();
      const { root: recordedRoot } = await recordingOf(receipt);
      const startedAt = receipt.stages.find(item => item.id === "inject")?.startedAt ?? Infinity;
      const appliedAt = fresh.length === 1 && fresh[0].applied_at ? Date.parse(fresh[0].applied_at) : NaN;
      if (fresh.length !== 1 || fresh[0].mode !== receipt.options.injectMode ||
        fresh[0].language !== receipt.options.targetLang || fresh[0].changed_files < 1 ||
        !Number.isFinite(appliedAt) || appliedAt < startedAt - 1000 || appliedAt > Date.now() + 30_000 ||
        !samePath(recordedRoot, injectionStatus.game_root)) return { outcome: "blocked" };
      return { outcome: "done", result: { ...saved, injectedRoot: recordedRoot } };
    }
    const { root: recordedRoot } = await recordingOf(receipt);
    if (stage !== "pack" || !saved?.outputPath || !samePath(root, recordedRoot)) return { outcome: "blocked" };
    assertScope(receipt);
    // ZIP application status cannot establish pack completion. Verify the exact
    // owned destination and its manifest instead: the patch of another run stays.
    const verified = await patchVerify({ game_path: root, zip_path: saved.outputPath }).catch(() => null);
    assertScope(receipt);
    if (!verified) return { outcome: "retry" }; // no whole patch there
    const manifest = verified.manifest as Record<string, unknown> | null;
    const startedAt = receipt.stages.find(item => item.id === "pack")?.startedAt ?? Infinity;
    const createdAt = typeof manifest?.created_at === "string" ? Date.parse(manifest.created_at) : NaN;
    if (!manifest || manifest.engine !== receipt.project.format_id || manifest.language !== receipt.options.targetLang ||
      typeof manifest.patch_id !== "string" || !manifest.patch_id ||
      (saved.patchId !== undefined && saved.patchId !== manifest.patch_id) ||
      !Number.isFinite(createdAt) || createdAt < startedAt - 1000 || createdAt > Date.now() + 30_000 ||
      !Array.isArray(manifest.files) || manifest.files.length < 1 ||
      !["Clean", "AlreadyApplied"].includes(verified.outcome) || verified.backup_compromised || verified.conflicts.length > 0) {
      return { outcome: "blocked" };
    }
    return { outcome: "done", result: { ...saved, patchId: manifest.patch_id } };
  },
};

export const useFastWorkflowStore = create<FastWorkflowStore>((set, get) => ({
  receipt: null, isRunning: false, cancelRequested: false, error: null,
  load(project) {
    if (get().isRunning) return;
    try {
      set({ receipt: readFastWorkflowReceipt(draftProjectKey(project), undefined, true), error: null, cancelRequested: false });
    } catch (error) {
      set({ error: error instanceof Error ? error.message : String(error) });
    }
  },
  cancel() {
    if (!get().isRunning) return;
    set({ cancelRequested: true });
    activeController?.abort();
  },
  async start(project, options, fresh = false) {
    if (get().isRunning || useQueueStore.getState().isRunning || useEditorStore.getState().isTranslating) {
      set({ error: "fastWorkflow.busy" });
      return;
    }
    let receipt: FastWorkflowReceipt;
    try {
      const stored = readFastWorkflowReceipt(draftProjectKey(project), undefined, true);
      if (fresh && stored && (hasUncertainWorkflowWrite(stored) || stored.stages.some(stage =>
        (stage.id === "translate" || stage.id === "translateTarget") && stage.status !== "done" &&
        !!stage.result?.jobId && !stage.result.providerCompleted))) throw failure("reconcileBlocked");
      if (!fresh && stored && !canResumeFastWorkflow(stored, draftProjectKey(project), options)) throw failure("optionsChanged");
      receipt = !fresh && stored ? stored : createFastWorkflowReceipt(project, options);
      assertScope(receipt);
      if (!availableInjectModes(project.supported_modes).includes(options.injectMode)) throw failure("invalidOptions");
      writeFastWorkflowReceipt(receipt);
    } catch (error) {
      set({ error: error instanceof Error ? error.message : String(error) });
      return;
    }
    const controller = new AbortController();
    activeController = controller;
    // Reserve the existing queue/single-job gate for the entire workflow.
    useEditorStore.getState().setTranslating(true);
    set({ receipt, isRunning: true, cancelRequested: false, error: null });
    try {
      const final = await runFastWorkflow(receipt, fastWorkflowAdapter, {
        signal: controller.signal,
        onChange(next) {
          set({ receipt: next, error: next.error ?? null });
          writeFastWorkflowReceipt(next);
        },
      });
      set({ receipt: final, error: final.error ?? null });
    } catch (error) {
      set({ error: error instanceof Error ? error.message : String(error) });
    } finally {
      activeController = null;
      useEditorStore.getState().setTranslating(false);
      set({ isRunning: false });
      const current = useProjectStore.getState().project;
      if (current) await invalidateProjectData(queryClient, draftProjectKey(current), "active");
    }
  },
}));
