import { IS_TAURI } from "../lib/runtime";
import { useEffect, useRef, useState } from "react";
import { Download, CheckCircle, AlertCircle } from "lucide-react";
import type { Update } from "@tauri-apps/plugin-updater";
import { t as translateStandalone, useT } from "../lib/i18n";
import { getActiveJobs } from "../lib/api";
import { addLog } from "../stores/logStore";

type UpdateFailureKey = "update.desktopOnly" | "update.checkFailedHint" | "update.installFailedHint" | "update.restartFailedHint" | "update.jobRunning";
type UpdateRetry = "check" | "install" | "restart";

type UpdateState =
  | { kind: "idle" }
  | { kind: "checking" }
  | { kind: "upToDate" }
  | { kind: "available"; version: string; notes: string }
  | { kind: "downloading"; progress: number }
  | { kind: "installing" }
  | { kind: "installed" }
  | { kind: "error"; messageKey: UpdateFailureKey; retry?: UpdateRetry };

function updateFailure(error: unknown, messageKey: UpdateFailureKey, retry: UpdateRetry): UpdateState {
  const detail = error instanceof Error ? error.message : String(error);
  addLog("error", translateStandalone(messageKey === "update.checkFailedHint" ? "update.checkFailed" : "update.failed"), detail, "updater");
  return { kind: "error", messageKey, retry };
}

const FOCUS_RING = "focus:outline-none focus:ring-2 focus:ring-accent-fg";

/** Installing relaunches Locust, which would cut running work short. */
async function jobIsRunning(): Promise<boolean> {
  try {
    const jobs = await getActiveJobs();
    return jobs.translation !== null || jobs.patches.length > 0 || jobs.project;
  } catch {
    // An unreachable backend has no job of its own to interrupt.
    return false;
  }
}

// The one mounted checker owns the visible check; the sidebar version label triggers it.
let manualCheck: (() => Promise<void>) | null = null;

/** Run a visible update check: unlike the silent startup check, results and failures are shown. */
export function requestUpdateCheck(): Promise<void> {
  return manualCheck ? manualCheck() : Promise.resolve();
}

export default function UpdateChecker() {
  const t = useT();
  const [state, setState] = useState<UpdateState>({ kind: "idle" });

  // React state updates are deferred; a ref claims ownership before any await.
  const busy = useRef(false);
  const latestCheck = useRef<(silent?: boolean) => Promise<void>>(async () => {});
  const runningCheck = useRef<{ silent: boolean; done: Promise<void> } | null>(null);
  // Kept for another try, so that nothing is downloaded twice, until a check
  // finds another version.
  const readyUpdate = useRef<Update | null>(null);

  const checkForUpdate = async (silent = false) => {
    const running = runningCheck.current;
    if (running) {
      if (!silent) {
        // The user asks while the startup check runs: from now on it is shown.
        running.silent = false;
        setState({ kind: "checking" });
      }
      return running.done;
    }
    if (busy.current) return;
    if (!IS_TAURI) {
      if (!silent) setState({ kind: "error", messageKey: "update.desktopOnly" });
      return;
    }
    busy.current = true;
    if (!silent) setState({ kind: "checking" });
    const check = { silent, done: Promise.resolve() };
    runningCheck.current = check;
    check.done = runCheck(check);
    return check.done;
  };

  const runCheck = async (request: { silent: boolean }) => {
    try {
      const { check } = await import("@tauri-apps/plugin-updater");
      const update = await check();
      if (update) {
        if (readyUpdate.current?.version !== update.version) readyUpdate.current = null;
        setState({ kind: "available", version: update.version, notes: update.body ?? "" });
      } else {
        setState({ kind: request.silent ? "idle" : "upToDate" });
      }
    } catch (error: unknown) {
      if (request.silent) {
        const detail = error instanceof Error ? error.message : String(error);
        addLog("warning", t("update.checkFailed"), detail, "updater");
        setState({ kind: "idle" });
      } else {
        setState(updateFailure(error, "update.checkFailedHint", "check"));
      }
    } finally {
      runningCheck.current = null;
      busy.current = false;
    }
  };
  latestCheck.current = checkForUpdate;

  const restartInstalled = async () => {
    if (!IS_TAURI || busy.current) return;
    busy.current = true;
    try {
      if (await jobIsRunning()) {
        setState({ kind: "error", messageKey: "update.jobRunning", retry: "restart" });
        return;
      }
      setState({ kind: "installed" });
      const { relaunch } = await import("@tauri-apps/plugin-process");
      await relaunch();
    } catch (error: unknown) {
      setState(updateFailure(error, "update.restartFailedHint", "restart"));
    } finally {
      busy.current = false;
    }
  };

  const downloadAndInstall = async () => {
    if (!IS_TAURI || busy.current) return;
    busy.current = true;
    let installed = false;
    try {
      if (await jobIsRunning()) {
        setState({ kind: "error", messageKey: "update.jobRunning", retry: "install" });
        return;
      }
      const update = readyUpdate.current ?? await download();
      if (!update) {
        setState({ kind: "upToDate" });
        return;
      }
      if (await jobIsRunning()) {
        setState({ kind: "error", messageKey: "update.jobRunning", retry: "install" });
        return;
      }
      setState({ kind: "installing" });
      await update.install();

      installed = true;
      readyUpdate.current = null; // Its bytes are gone.
      setState({ kind: "installed" });
      const { relaunch } = await import("@tauri-apps/plugin-process");
      await relaunch();
    } catch (error: unknown) {
      setState(installed
        ? updateFailure(error, "update.restartFailedHint", "restart")
        : updateFailure(error, "update.installFailedHint", "install"));
    } finally {
      busy.current = false;
    }
  };

  const download = async (): Promise<Update | null> => {
    setState({ kind: "downloading", progress: 0 });
    const { check } = await import("@tauri-apps/plugin-updater");
    const update = await check();
    if (!update) return null;
    let totalBytes = 0;
    let downloaded = 0;
    // Download and install separately: a job may start while the download
    // runs, and installing (an MSI exits Locust) would cut it short.
    await update.download((ev) => {
      if (ev.event === "Started") {
        totalBytes = ev.data.contentLength ?? 0;
      } else if (ev.event === "Progress") {
        downloaded += ev.data.chunkLength;
        const progress = totalBytes > 0 ? Math.min(100, (downloaded / totalBytes) * 100) : 0;
        setState({ kind: "downloading", progress });
      } else if (ev.event === "Finished") {
        setState({ kind: "installing" });
      }
    });
    readyUpdate.current = update;
    return update;
  };

  // Check silently on mount
  useEffect(() => {
    if (IS_TAURI) {
      checkForUpdate(true).catch(() => {});
    }
  }, []);

  // "Later" only hides the automatic prompt; a manual check can always run again.
  useEffect(() => {
    const run = () => latestCheck.current(false);
    manualCheck = run;
    return () => {
      if (manualCheck === run) manualCheck = null;
    };
  }, []);

  if (state.kind === "idle") return null;

  return (
    // Messages use the right side and dialogs have their buttons there.
    <div className="fixed bottom-12 left-4 z-[100] max-w-md">
      {state.kind === "checking" && (
        <div className="bg-blue-50 dark:bg-blue-900/30 border border-blue-200 dark:border-blue-800 rounded-lg shadow-lg p-3 flex items-center gap-2 text-body">
          <div className="animate-spin h-4 w-4 border-2 border-blue-500 dark:border-blue-400 border-t-transparent dark:border-t-transparent rounded-full" />
          <span>{t("update.checking")}</span>
        </div>
      )}

      {state.kind === "upToDate" && (
        <div className="bg-success-muted text-success border border-success rounded-lg shadow-lg p-3 flex items-center gap-2 text-body">
          <CheckCircle size={16} className="text-success" />
          <span className="flex-1">{t("update.upToDate")}</span>
          <button
            type="button"
            onClick={() => setState({ kind: "idle" })}
            aria-label={t("common.dismiss")}
            className={`rounded text-text-muted hover:text-text ${FOCUS_RING}`}
          >
            <span aria-hidden="true">✕</span>
          </button>
        </div>
      )}

      {state.kind === "available" && (
        <div className="bg-surface text-text border border-accent-fg rounded-lg shadow-xl p-4">
          <div className="flex items-start gap-2">
            <Download className="text-accent-fg flex-shrink-0 mt-0.5" size={20} />
            <div className="flex-1">
              <div className="font-semibold text-body">
                {t("update.available", { version: state.version })}
              </div>
              {state.notes && (
                <div className="text-caption text-text-muted mt-1 max-h-32 overflow-y-auto whitespace-pre-wrap">
                  {state.notes}
                </div>
              )}
              <p className="text-caption text-text-muted mt-2">{t("update.closes")}</p>
              <div className="flex gap-2 mt-3">
                <button
                  type="button"
                  onClick={downloadAndInstall}
                  disabled={busy.current}
                  className={`px-3 py-1.5 bg-accent hover:bg-accent-hover text-white rounded text-body font-medium ${FOCUS_RING}`}
                >
                  {t("update.download")}
                </button>
                <button
                  type="button"
                  onClick={() => setState({ kind: "idle" })}
                  className={`px-3 py-1.5 bg-surface-muted text-text rounded text-body ${FOCUS_RING}`}
                >
                  {t("common.later")}
                </button>
              </div>
            </div>
          </div>
        </div>
      )}

      {state.kind === "downloading" && (
        <div className="bg-surface text-text border border-border rounded-lg shadow-xl p-4">
          <div className="text-body font-semibold mb-2">{t("update.downloading")}</div>
          <div className="w-full bg-border rounded-full h-2">
            <div
              className="bg-accent h-2 rounded-full transition-all"
              style={{ width: `${state.progress}%` }}
            />
          </div>
          <div className="text-caption text-text-muted mt-1">
            {state.progress.toFixed(0)}%
          </div>
        </div>
      )}

      {state.kind === "installing" && (
        <div className="bg-surface text-text border border-border rounded-lg shadow-xl p-4 text-body">
          {t("update.installing")}
        </div>
      )}

      {state.kind === "installed" && (
        <div className="bg-success-muted text-success border border-success rounded-lg shadow-lg p-3 flex items-center gap-2 text-body">
          <CheckCircle size={16} className="text-success" />
          <span>{t("update.installed")}</span>
        </div>
      )}

      {state.kind === "error" && (
        <div className="bg-danger-muted text-danger border border-danger rounded-lg shadow-lg p-3 flex items-center gap-2 text-body">
          <AlertCircle size={16} className="text-danger flex-shrink-0" />
          <div className="flex-1">
            <div className="font-semibold">{t(state.messageKey === "update.jobRunning" ? "update.waiting" : state.messageKey === "update.checkFailedHint" || state.messageKey === "update.desktopOnly" ? "update.checkFailed" : "update.failed")}</div>
            <div className="text-caption text-text-muted">{t(state.messageKey)}</div>
            {state.retry && (
              <button
                type="button"
                onClick={state.retry === "install" ? downloadAndInstall : state.retry === "restart" ? restartInstalled : () => checkForUpdate()}
                disabled={busy.current}
                className={`mt-2 rounded font-medium hover:underline ${FOCUS_RING}`}
              >
                {t(state.retry === "restart" ? "update.restart" : "common.retry")}
              </button>
            )}
          </div>
          <button
            type="button"
            onClick={() => setState({ kind: "idle" })}
            aria-label={t("common.dismiss")}
            className={`rounded text-text-muted hover:text-text ${FOCUS_RING}`}
          >
            <span aria-hidden="true">✕</span>
          </button>
        </div>
      )}
    </div>
  );
}

/** Manual "check for updates" trigger — can be used from a menu button */
export async function triggerUpdateCheck(): Promise<UpdateState> {
  if (!IS_TAURI) {
    return { kind: "error", messageKey: "update.desktopOnly" };
  }
  try {
    const { check } = await import("@tauri-apps/plugin-updater");
    const update = await check();
    if (update) {
      return { kind: "available", version: update.version, notes: update.body ?? "" };
    }
    return { kind: "upToDate" };
  } catch (error: unknown) {
    return updateFailure(error, "update.checkFailedHint", "check");
  }
}
