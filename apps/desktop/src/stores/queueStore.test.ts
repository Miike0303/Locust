import assert from "node:assert/strict";
import { afterEach, beforeEach, test } from "node:test";
import { registerHooks } from "node:module";
import { focusManager, onlineManager, QueryObserver } from "@tanstack/react-query";
import { projectScopedQueryEnabled } from "../lib/projectScope.ts";
import { queryClient } from "../lib/queryClient.ts";
import { draftProjectKey } from "./draftStore.ts";
import {
  getProjectOpenChoice, resolveProjectOpenChoice,
  type ProjectOpenChoice, type ProjectOpenChoiceRequest,
} from "../lib/openProjectFlow.ts";
import type { ProjectOpenPreflight, TranslationStartParams } from "../lib/api.ts";

const h = {
  calls: [] as string[], toasts: [] as unknown[][],
  logs: [] as unknown[][], jobError: null as string | null,
  connectedIds: [] as string[], manualSockets: false, cancelledIds: [] as string[], cancelError: null as Error | null, startError: null as Error | null,
  batchErrors: [] as string[], translated: 1, remaining: undefined as number | undefined, progressTotal: 100, onJob: () => {},
  opened: {} as object, preflightOf: null as null | ((path: string) => ProjectOpenPreflight),
  stats: {} as object, runs: [] as object[],
  openedPaths: [] as string[], onOpen: async (_path: string) => {},
  preflight: { kind: "resume_available", database_path: "/fixture/game.locust.db", project_path: "/fixture/game", format_id: "renpy" } as ProjectOpenPreflight,
};
(globalThis as any).__resumeQueue = h;
registerHooks({
  load(url, context, nextLoad) {
    const stubs: Record<string, string> = {
      "/src/lib/api.ts": `const h=globalThis.__resumeQueue;
        const result={project_path:'/fixture/game',project_name:'Fixture',format_id:'renpy',total_strings:1,supported_modes:['replace'],database_path:'/fixture/game.locust.db',extraction_warnings:['Saved warning'],added:0,updated:0,stale_source_reset:0,removed:0,preserved_translations:0};
        export async function preflightProjectOpen(path){h.calls.push('preflight');return h.preflightOf?.(path)??h.preflight;}
        export async function openProject(path){h.calls.push('extract');h.openedPaths.push(path);await h.onOpen(path);return {...result,project_path:path,database_path:path+'.locust.db',...h.opened};}
        export async function resumeProject(){h.calls.push('resume');return result;}
        export async function getStats(){return h.stats;}
        export async function getTranslationRuns(){return h.runs;}
        export async function startTranslation(){h.calls.push('translate');if(h.startError)throw h.startError;return {job_id:'job'};}
        export async function cancelTranslation(id){h.calls.push('cancelTranslation');h.cancelledIds.push(id);if(h.cancelError)throw h.cancelError;}
        export async function getWsUrl(id){h.connectedIds.push(id);return 'ws://fixture/translation';}
        export async function validate(){h.calls.push('validate');return {validation:{issues_found:0}};}`,
      "/src/stores/logStore.ts": `export function addLog(...args){globalThis.__resumeQueue.logs.push(args);}`,
      "/src/stores/toastStore.ts": `export function addToast(...args){globalThis.__resumeQueue.toasts.push(args);}`,
    };
    const path = url.replace(/\\/g, "/");
    const key = Object.keys(stubs).find(key => path.endsWith(key));
    return key ? { format: "module", source: stubs[key], shortCircuit: true } : nextLoad(url, context);
  },
});
// Exercise real waitForJob and WS dispatch so dropped batch events cannot hide
// behind a mock that already knows the expected queue result.
class JobSocket {
  static instances: JobSocket[] = [];
  onopen: (() => void) | null = null;
  onerror: (() => void) | null = null;
  closed = false;
  onmessage: ((event: { data: string }) => void) | null = null;
  onclose: (() => void) | null = null;
  constructor() {
    JobSocket.instances.push(this);
    if (h.manualSockets) return;
    queueMicrotask(() => {
      for (const error of h.batchErrors) this.emit({ type: "batch_failed", error });
      this.emit({ type: "batch_completed", completed: 99, total: h.progressTotal, cost_so_far: 1 });
      h.onJob();
      this.emit(h.jobError !== null
        ? { type: "failed", error: h.jobError }
        : { type: "completed", total_translated: h.translated, remaining: h.remaining, total_cost: 0.25, cost_is_complete: true, duration_secs: 1 });
    });
  }
  emit(data: unknown) { this.onmessage?.({ data: JSON.stringify(data) }); }
  close() { this.closed = true; this.onclose?.(); }
}
(globalThis as any).WebSocket = JobSocket;
const params: TranslationStartParams = {
  provider_id: "mock", options: {
    source_lang: "ja", target_lang: "en", batch_size: 1, max_concurrent: 1,
    cost_limit_usd: null, game_context: null, use_glossary: false, use_memory: false, skip_approved: true,
  },
};
const storageDescriptor = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
const startupItem = {
  id: "interrupted", projectName: "Game", projectPath: "/game", formatId: null, status: "translating",
  error: null, validationIssues: null, validationError: null,
  progress: { completed: 3, total: 10, costSoFar: 0.5, costIsComplete: false, startedAt: 123 },
};
Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
  getItem(key: string) { return key === "locust.queue.v1" ? JSON.stringify({
    version: 1, items: [startupItem], translationParams: params, history: [],
    isRunning: true, isPanelOpen: true, cancelRequested: true, globalProgress: startupItem.progress,
  }) : null; }, setItem() {}, removeItem() {},
} });
const { useQueueStore: queue } = await import("./queueStore.ts");
if (storageDescriptor) Object.defineProperty(globalThis, "localStorage", storageDescriptor);
else Reflect.deleteProperty(globalThis, "localStorage");
const { restoreQueue, serializeQueue } = await import("../lib/queuePersistence.ts");
const { useProjectStore: project } = await import("./projectStore.ts");
const { useEditorStore: editor } = await import("./editorStore.ts");
const { setLocale, t } = await import("../lib/i18n/index.ts");
const { ApiError, localizeApiError } = await import("../lib/apiError.ts");
const originalProject = { path: "/other", format_id: "renpy", name: "Other" };
beforeEach(() => {
  const pending = getProjectOpenChoice();
  if (pending) resolveProjectOpenChoice(pending, "cancel");
  queue.setState({ items: [], history: [], isRunning: false, cancelRequested: false, globalProgress: null, translationParams: params });
  editor.setState({ isTranslating: false });
  project.getState().setProject(originalProject);
  h.connectedIds = []; h.manualSockets = false; h.cancelledIds = []; h.cancelError = null; h.startError = null; JobSocket.instances = [];
  h.calls = []; h.toasts = []; h.logs = []; h.jobError = null; h.openedPaths = [];
  h.batchErrors = []; h.translated = 1; h.remaining = undefined; h.progressTotal = 100; h.onJob = () => {};
  h.onOpen = async () => {}; h.opened = {}; h.preflightOf = null;
  h.stats = { total: 1, pending: 1, translated: 0, reviewed: 0, approved: 0, error: 0 }; h.runs = [];
  h.preflight = { kind: "resume_available", database_path: "/fixture/game.locust.db", project_path: "/fixture/game", format_id: "renpy" };
  setLocale("en");
});

async function pendingChoice(): Promise<ProjectOpenChoiceRequest> {
  // Yield to the real dynamic import, not a network or browser fixture.
  for (let i = 0; i < 100 && queue.getState().isRunning && !getProjectOpenChoice(); i++) {
    await new Promise<void>(resolve => setImmediate(resolve));
  }
  const request = getProjectOpenChoice();
  assert.ok(request, "queue must wait for a choice instead of extracting/translating");
  assert.ok(!h.calls.includes("translate"));
  return request;
}

for (const choice of ["resume", "refresh", "cancel"] as const satisfies readonly ProjectOpenChoice[]) {
  test(`queue ${choice} waits for the shared choice and cancel never translates`, async () => {
    queue.getState().addItem("/fixture/game");
    const running = queue.getState().startQueue();
    const request = await pendingChoice();
    assert.deepEqual(h.calls, ["preflight"]);
    resolveProjectOpenChoice(request, choice);
    await running;
    if (choice === "cancel") {
      assert.deepEqual(h.calls, ["preflight"]);
      assert.equal(queue.getState().items[0].status, "cancelled");
      assert.equal(project.getState().project, originalProject);
      assert.ok(!h.toasts.some(([level]) => level === "success"));
    } else {
      assert.deepEqual(h.calls, ["preflight", choice === "resume" ? "resume" : "extract", "translate", "validate"]);
      assert.equal(queue.getState().items[0].status, "done");
      assert.equal(project.getState().project?.database_path, "/fixture/game.locust.db");
      assert.deepEqual(project.getState().project?.extraction_warnings, ["Saved warning"]);
    }
    assert.equal(queue.getState().isRunning, false);
    assert.equal(queue.getState().globalProgress, null);
  });
}

test("queue cancellation while choosing closes the choice without opening either project", async () => {
  queue.getState().addItem("/fixture/game");
  queue.getState().addItem("/fixture/next");
  const running = queue.getState().startQueue();
  await pendingChoice();
  queue.getState().cancelQueue();
  await running;
  assert.equal(getProjectOpenChoice(), null);
  assert.deepEqual(h.calls, ["preflight"]);
  assert.deepEqual(queue.getState().items.map(i => i.status), ["cancelled", "pending"]);
  assert.equal(project.getState().project, originalProject);
});

test("cancelled choice aborts only that queue item and is not reported as all completed", async () => {
  queue.getState().addItem("/fixture/game");
  queue.getState().addItem("/fixture/next");
  const running = queue.getState().startQueue();
  resolveProjectOpenChoice(await pendingChoice(), "cancel");
  // First choice is consumed before the second preflight is allowed to proceed.
  const next = await pendingChoice();
  resolveProjectOpenChoice(next, "resume");
  await running;
  assert.deepEqual(queue.getState().items.map(i => i.status), ["cancelled", "done"]);
  assert.equal(h.calls.filter(c => c === "translate").length, 1);
  assert.ok(!h.toasts.some(([, message]) => message === t("queue.toast.allDone")));
});

test("a game that is added while the queue runs has its turn", async () => {
  h.preflight = { kind: "extract" };
  queue.getState().addItem("/fixture/first");
  queue.getState().addItem("/fixture/mistake");
  let last = true;
  h.onOpen = async path => {
    if (path === "/fixture/first") {
      queue.getState().addItem("/fixture/second");
      queue.getState().removeItem(queue.getState().items.find(item => item.projectPath === "/fixture/mistake")!.id);
    }
    if (path === "/fixture/second" && last) { last = false; queue.getState().addItem("/fixture/third"); }
  };
  await queue.getState().startQueue();
  assert.deepEqual(h.openedPaths, ["/fixture/first", "/fixture/second", "/fixture/third"]);
  assert.deepEqual(queue.getState().items.map(item => item.status), ["done", "done", "done"]);
  assert.deepEqual(h.toasts.filter(([, message]) => message === t("queue.toast.allDone")).length, 1);
});

test("plain queued folder still extracts and translates without a choice", async () => {
  h.preflight = { kind: "extract" };
  queue.getState().addItem("/fixture/game");
  await queue.getState().startQueue();
  assert.equal(getProjectOpenChoice(), null);
  assert.deepEqual(h.calls, ["preflight", "extract", "translate", "validate"]);
  assert.equal(queue.getState().items[0].status, "done");
});

for (const locale of ["en", "es"] as const) test(`queue leaves a game alone that is translated into another language in ${locale}`, async () => {
  setLocale(locale);
  h.preflight = { kind: "extract" };
  h.stats = { total: 9, pending: 4, translated: 5, reviewed: 0, approved: 0, error: 0 };
  h.runs = [{ target_lang: "fr", strings_translated: 5 }];
  queue.getState().addItem("/fixture/french");
  queue.getState().addItem("/fixture/new");
  h.onOpen = async path => {
    if (path === "/fixture/new") h.stats = { total: 9, pending: 9, translated: 0, reviewed: 0, approved: 0, error: 0 };
  };
  await queue.getState().startQueue();
  const [french, next] = queue.getState().items;
  assert.equal(french.status, "error");
  assert.equal(french.error, t("queue.otherLanguage", { held: "Français", target: "English" }));
  assert.equal(next.status, "done", "the other games go on");
  assert.equal(h.calls.filter(call => call === "translate").length, 1);
});

test("the questions about all games come before the first one is translated", async () => {
  const asks = h.preflight;
  h.preflightOf = path => path.endsWith("saved") ? { ...asks, project_path: path } as ProjectOpenPreflight : { kind: "extract" };
  for (const name of ["first", "saved", "also-saved"]) queue.getState().addItem(`/fixture/${name}`);
  const running = queue.getState().startQueue();
  const first = await pendingChoice();
  assert.equal(first.gamePath, "/fixture/saved");
  resolveProjectOpenChoice(first, "resume");
  const second = await pendingChoice();
  assert.equal(second.gamePath, "/fixture/also-saved");
  assert.ok(!h.calls.includes("extract"));
  resolveProjectOpenChoice(second, "cancel");
  await running;
  assert.equal(getProjectOpenChoice(), null);
  assert.deepEqual(queue.getState().items.map(i => i.status), ["done", "done", "cancelled"]);
  assert.deepEqual(h.calls.filter(call => ["extract", "resume", "translate"].includes(call)), ["extract", "translate", "resume", "translate"]);
  assert.equal(h.calls.filter(call => call === "preflight").length, 5, "a cancelled game is not opened again");
});

test("a game that cannot be examined does not stop the questions about the others", async () => {
  h.preflightOf = path => {
    if (path.endsWith("broken")) throw new Error("fixture: unreadable");
    return { kind: "extract" };
  };
  for (const name of ["broken", "good"]) queue.getState().addItem(`/fixture/${name}`);
  await queue.getState().startQueue();
  assert.deepEqual(queue.getState().items.map(i => i.status), ["error", "done"]);
});

for (const locale of ["en", "es"] as const) test(`the queue says what opening a game changed in ${locale}`, async () => {
  setLocale(locale);
  h.preflight = { kind: "extract" };
  h.opened = { stale_source_reset: 3, extraction_warnings: ["a.rpy: unreadable", "b.rpy: unreadable"], persistence_warning: "disk" };
  queue.getState().addItem("/fixture/game");
  await queue.getState().startQueue();
  assert.equal(queue.getState().items[0].status, "done");
  const shown = h.toasts.filter(([level]) => level === "warning").map(([, message]) => String(message));
  assert.ok(shown.some(message => message.includes(t("welcome.toast.staleReset", { count: 3 }))), shown.join());
  const warnings = t("queue.toast.openWarnings", { name: "Fixture", count: 2 });
  assert.ok(shown.includes(warnings));
  assert.ok(h.logs.some(([level, message, detail]) => level === "warning" && message === warnings && detail === "a.rpy: unreadable\nb.rpy: unreadable"));
  assert.ok(h.logs.some(([level, , detail]) => level === "warning" && detail === "Fixture: disk"));
});

test("a game added by its program is saved with the folder that was opened", async () => {
  h.preflight = { kind: "extract" };
  h.opened = { project_path: "/fixture/game", database_path: "/fixture/game.locust.db" };
  queue.getState().addItem("/fixture/game/Game.exe");
  let saved: ReturnType<typeof queue.getState> | null = null;
  const stop = queue.subscribe(state => { if (state.activeJob) saved ??= state; });
  await queue.getState().startQueue();
  stop();
  assert.ok(saved);
  const { items, activeJob } = saved as ReturnType<typeof queue.getState>;
  assert.equal(items[0].projectPath, "/fixture/game");
  const snapshot = serializeQueue({ items, activeJob, translationParams: params, history: [] })!;
  const read = restoreQueue(snapshot);
  assert.equal(read.activeJob?.jobId, "job");
});

for (const locale of ["en", "es"] as const) {
  test(`queue row localizes terminal provider failure and logs raw detail once in ${locale}`, async () => {
    setLocale(locale);
    h.preflight = { kind: "extract" };
    const raw = "provider error: Claude returned status 403 Forbidden: opaque response  ";
    h.jobError = raw;
    queue.getState().addItem("/fixture/game");
    await queue.getState().startQueue();
    const item = queue.getState().items[0];
    assert.equal(item.status, "error");
    assert.equal(item.error, locale === "es"
      ? "Claude rechazó la clave API. Revísela en Ajustes → Proveedores."
      : "Claude rejected the API key. Check it in Settings → Providers.");
    assert.deepEqual(h.logs.filter(([, , detail]) => detail === raw), [
      ["error", t("activity.queue.itemFailed", { name: "game" }), raw, "queue"],
    ]);
    assert.ok(!h.logs.some(([, message]) => String(message).includes(raw)));
    assert.ok(!h.calls.includes("validate"));
    assert.equal(queue.getState().isRunning, false);
    assert.equal(queue.getState().globalProgress, null);
  });
}

test("queue keeps unknown diagnostics and stream-loss localization", async () => {
  setLocale("es");
  h.preflight = { kind: "extract" };
  for (const raw of ["unknown provider failure", "provider error: OpenAI malformed response: first\nsecond", "ws.jobStreamLost"]) {
    queue.setState({ items: [] });
    h.logs = []; h.jobError = raw;
    queue.getState().addItem("/fixture/game");
    await queue.getState().startQueue();
    assert.equal(queue.getState().items[0].error, raw === "ws.jobStreamLost" ? t("ws.jobStreamLost") : raw);
    assert.equal(h.logs.filter(([, , detail]) => detail === raw).length, 1);
  }
});

test("queue reports rows still pending after a fallback that only covered part of them", async () => {
  // 1,000 rows: the first provider failed 400 of them and the fallback, whose
  // own total is those 400, translated 320. The job total adds both providers.
  h.preflight = { kind: "extract" };
  h.batchErrors = ["provider unavailable"];
  h.progressTotal = 400; h.translated = 920; h.remaining = 80;
  queue.getState().addItem("/fixture/game");
  await queue.getState().startQueue();
  const item = queue.getState().items[0];
  assert.equal(item.status, "error");
  assert.ok(item.error?.includes(t("queue.completedWithErrors", { name: "Fixture", translated: 920, count: 1 })));
  assert.equal(item.progress.completed, 920);
  assert.equal(item.progress.total, 1000);
  assert.ok(!h.toasts.some(([severity]) => severity === "success"));
  assert.ok(!h.calls.includes("validate"));
});

test("queue completes when no row is pending although a provider pass reported a larger total", async () => {
  // Rows approved by hand while the job ran: nothing is left for a retry.
  h.preflight = { kind: "extract" };
  h.batchErrors = ["provider unavailable"];
  h.progressTotal = 100; h.translated = 98; h.remaining = 0;
  queue.getState().addItem("/fixture/game");
  await queue.getState().startQueue();
  assert.equal(queue.getState().items[0].status, "done");
  assert.ok(h.calls.includes("validate"));
});

for (const locale of ["en", "es"] as const) {
  test(`queue fallback recovery reaching the progress total validates and completes in ${locale}`, async () => {
    setLocale(locale);
    h.preflight = { kind: "extract" };
    h.batchErrors = ["provider error: OpenAI returned status 401 Unauthorized"];
    for (const translated of [100, 101]) {
      h.translated = translated; h.opened = { extraction_warnings: [] };
      h.calls = []; h.toasts = []; h.logs = [];
      queue.getState().addItem("/fixture/game");
      await queue.getState().startQueue();
      const item = queue.getState().items[0];
      assert.equal(item.status, "done");
      assert.equal(item.error, null);
      assert.equal(item.progress.completed, translated);
      assert.equal(item.progress.total, 100);
      assert.equal(item.validationIssues, 0);
      assert.ok(h.calls.includes("validate"));
      assert.deepEqual(h.toasts, [
        ["success", t("queue.toast.itemDone", { name: "Fixture" })],
        ["success", t("queue.toast.allDone")],
      ]);
      assert.equal(h.logs.filter(([, , detail]) => detail === h.batchErrors[0]).length, 1);
      assert.equal(queue.getState().isRunning, false);
      assert.equal(queue.getState().globalProgress, null);
      queue.getState().clearCompleted();
      assert.equal(queue.getState().items.length, 0);
    }
  });

  test(`queue batch failures with an unknown total retain warning or failure outcomes in ${locale}`, async () => {
    setLocale(locale);
    h.preflight = { kind: "extract" };
    h.batchErrors = ["provider unavailable"];
    h.progressTotal = 0;
    for (const translated of [2, 0]) {
      h.translated = translated;
      h.calls = []; h.toasts = [];
      queue.getState().addItem("/fixture/game");
      await queue.getState().startQueue();
      const item = queue.getState().items[0];
      assert.equal(item.status, "error");
      assert.equal(item.progress.total, 0);
      assert.equal(item.progress.completed, translated);
      assert.ok(!h.calls.includes("validate"));
      assert.equal(h.toasts[h.toasts.length - 1][0], translated > 0 ? "warning" : "error");
      queue.getState().removeItem(item.id);
    }
  });

  for (const translated of [2, 0]) {
    test(`queue ${translated ? "partial" : "total"} batch failure has a non-success row and notices in ${locale}`, async () => {
      setLocale(locale);
      h.preflight = { kind: "extract" };
      h.translated = translated;
      h.batchErrors = [
        "provider error: OpenAI returned status 401 Unauthorized: first opaque body",
        "provider error: Claude returned status 403 Forbidden: last opaque body  ",
      ];
      queue.getState().addItem("/fixture/game");
      await queue.getState().startQueue();
      const item = queue.getState().items[0];
      const reason = locale === "es"
        ? "Claude rechazó la clave API. Revísela en Ajustes → Proveedores."
        : "Claude rejected the API key. Check it in Settings → Providers.";
      const message = translated > 0
        ? t("queue.completedWithErrors", { name: "Fixture", translated, count: 2 })
        : t("queue.translationFailed", { name: "Fixture", count: 2 });
      const level = translated > 0 ? "warning" : "error";
      assert.equal(item.status, "error", "reuse the existing non-success row");
      assert.ok(item.error?.includes(message));
      assert.ok(item.error?.includes(reason));
      assert.ok(item.error?.includes(t("translate.pendingRetryHint")));
      assert.equal(item.progress.completed, translated, "terminal count overrides interim progress");
      assert.equal(item.progress.costSoFar, 0.25);
      assert.ok(h.toasts.some(([severity, text]) => severity === level && text === message));
      assert.ok(h.logs.some(([severity, text]) => severity === level && text === message));
      assert.ok(!h.toasts.some(([severity]) => severity === "success"));
      assert.equal(h.toasts[h.toasts.length - 1][0], level);
      for (const raw of h.batchErrors) {
        assert.equal(h.logs.filter(([, , detail]) => detail === raw).length, 1);
        assert.ok(!h.logs.some(([, summary]) => String(summary).includes(raw)));
      }
      assert.ok(!h.calls.includes("validate"), "validation must not overwrite the translation outcome");
      assert.equal(queue.getState().isRunning, false);
      assert.equal(queue.getState().globalProgress, null);
      queue.getState().clearCompleted();
      assert.equal(queue.getState().items.length, 1, "incomplete work stays visible");
    });
  }
}

test("queue batch failures do not leak into the next item or next run", async () => {
  h.preflight = { kind: "extract" };
  h.batchErrors = ["provider error: OpenAI returned status 401 Unauthorized"];
  h.onJob = () => { h.batchErrors = []; };
  queue.getState().addItem("/fixture/game");
  queue.getState().addItem("/fixture/next");
  await queue.getState().startQueue();
  assert.deepEqual(queue.getState().items.map(i => i.status), ["error", "done"]);
  assert.equal(h.toasts[h.toasts.length - 1][0], "warning");
  queue.getState().addItem("/fixture/last");
  await queue.getState().startQueue();
  assert.equal(queue.getState().items[2].status, "done");
  assert.equal(h.toasts[h.toasts.length - 1][0], "success");
});

test("queue cancellation after batch failure keeps the item cancelled and the next item pending", async () => {
  h.preflight = { kind: "extract" };
  h.batchErrors = ["provider error: OpenAI returned status 401 Unauthorized"];
  h.onJob = () => queue.getState().cancelQueue();
  h.opened = { extraction_warnings: [] };
  queue.getState().addItem("/fixture/game");
  queue.getState().addItem("/fixture/next");
  await queue.getState().startQueue();
  assert.deepEqual(queue.getState().items.map(i => i.status), ["cancelled", "pending"]);
  assert.equal(queue.getState().items[0].error, null);
  assert.equal(h.calls.filter(c => c === "translate").length, 1);
  assert.ok(!h.calls.includes("validate"));
  assert.ok(h.toasts.every(([level]) => level === "info"));
});

for (const action of ["retryItem", "retryFailed"] as const) {
  test(`${action} resets only failed/cancelled work and does nothing during a run`, () => {
    for (const path of ["/error", "/cancelled", "/done", "/pending", "/translating"]) queue.getState().addItem(path);
    queue.setState(s => ({ items: s.items.map((item, i) => ({ ...item,
      status: (["error", "cancelled", "done", "pending", "translating"] as const)[i],
      error: "old error", validationIssues: 4, validationError: "old validation",
      progress: { completed: 2, total: 8, costSoFar: 0.3, costIsComplete: true, startedAt: 123 },
    })) }));
    const before = queue.getState().items;
    const retry = () => action === "retryItem"
      ? before.forEach(item => queue.getState().retryItem(item.id)) : queue.getState().retryFailed();
    queue.setState({ isRunning: true }); retry();
    assert.equal(queue.getState().items, before);
    queue.setState({ isRunning: false }); retry();
    const after = queue.getState().items;
    for (const item of after.slice(0, 2)) {
      assert.equal(item.status, "pending");
      assert.equal(item.error, null); assert.equal(item.validationIssues, null); assert.equal(item.validationError, null);
      assert.deepEqual(item.progress, { completed: 0, total: 0, costSoFar: 0, costIsComplete: false, startedAt: null });
    }
    assert.deepEqual(after.slice(2), before.slice(2));
    assert.equal(queue.getState().translationParams, params);
    const unchanged = queue.getState().items;
    queue.getState().retryItem("missing");
    assert.equal(queue.getState().items, unchanged);
    assert.deepEqual(queue.getState().history, []);
  });
}

for (const outcome of ["done", "error", "cancelled"] as const) {
  test(`queue records ${outcome} once with the terminal snapshot and retries via startQueue`, async () => {
    h.preflight = { kind: "extract" };
    if (outcome === "error") h.jobError = "failed";
    if (outcome === "cancelled") h.onJob = () => queue.getState().cancelQueue();
    queue.getState().addItem("/fixture/game");
    await queue.getState().startQueue();
    const item = queue.getState().items[0];
    const [entry] = queue.getState().history;
    assert.equal(queue.getState().history.length, 1);
    assert.deepEqual(entry, { id: entry.id, projectName: item.projectName, projectPath: item.projectPath,
      status: outcome, finishedAt: entry.finishedAt, completed: item.progress.completed,
      total: item.progress.total, costSoFar: item.progress.costSoFar,
      costIsComplete: item.progress.costIsComplete === true, validationIssues: item.validationIssues });
    assert.equal(new Date(entry.finishedAt).toISOString(), entry.finishedAt);
    await queue.getState().startQueue();
    assert.equal(queue.getState().history.length, 1, "terminal items do not run again automatically");
    if (outcome !== "done") {
      h.jobError = null; h.onJob = () => {};
      queue.getState().retryItem(item.id);
      await queue.getState().startQueue();
      assert.equal(queue.getState().items[0].status, "done");
      assert.deepEqual(queue.getState().history.map(e => e.status), ["done", outcome]);
      assert.notEqual(queue.getState().history[0].id, entry.id);
      assert.deepEqual(queue.getState().history[1], entry, "retry preserves the previous attempt");
    }
    queue.getState().clearHistory();
    assert.deepEqual(queue.getState().history, []);
    assert.equal(queue.getState().items.length, 1);
  });
}

test("queue history retains only the latest 20 attempts", async () => {
  h.preflight = { kind: "extract" };
  for (let i = 0; i < 22; i++) queue.getState().addItem(`/fixture/${i}`);
  await queue.getState().startQueue();
  assert.equal(queue.getState().history.length, 20);
  assert.deepEqual(queue.getState().history.map(e => e.projectPath), Array.from({ length: 20 }, (_, i) => `/fixture/${21 - i}`));
});

test("queue startup restores durable work while all runtime state stays idle", () => {
  const initial = queue.getInitialState();
  assert.deepEqual(initial.items, [{ ...startupItem, status: "error", error: "queue.interrupted" }]);
  assert.deepEqual(initial.translationParams, params);
  assert.deepEqual(initial.history, []);
  assert.equal(initial.isRunning, false); assert.equal(initial.isPanelOpen, false);
  assert.equal(initial.cancelRequested, false); assert.equal(initial.globalProgress, null);
  assert.equal(initial.activeJobId, null); assert.equal(initial.disconnected, false);
});

test("queue persists every durable change including run history, but skips runtime-only updates", async () => {
  const descriptor = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const writes: any[] = [];
  let languages: any;
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem() { return null; }, removeItem() {},
    setItem(key: string, value: string) {
      if (key === "locust.translation.projects") { languages = JSON.parse(value); return; }
      assert.equal(key, "locust.queue.v1"); writes.push(JSON.parse(value));
    },
  } });
  try {
    const snapshot = () => writes[writes.length - 1];
    queue.getState().addItem("/fixture/game");
    assert.deepEqual(snapshot().items, queue.getState().items);
    queue.getState().setParams({ ...params, provider_id: "other" });
    assert.equal(snapshot().translationParams.provider_id, "other");
    const count = writes.length;
    queue.getState().setPanelOpen(true); queue.getState().setGlobalProgress(null);
    queue.setState({ activeJobId: "runtime-only", disconnected: true });
    assert.equal(writes.length, count);
    h.preflight = { kind: "extract" };
    await queue.getState().startQueue();
    assert.equal(snapshot().history.length, 1);
    assert.deepEqual(languages, [[draftProjectKey(project.getState().project!),
      { source: params.options.source_lang, target: params.options.target_lang }]], "the game keeps the languages of the queue");
    assert.equal(snapshot().history[0].status, "done");
    queue.getState().clearCompleted(); assert.deepEqual(snapshot().items, []);
    queue.getState().clearHistory(); assert.deepEqual(snapshot().history, []);
    assert.deepEqual(Object.keys(snapshot()).sort(), ["history", "items", "translationParams", "version"]);
  } finally {
    if (descriptor) Object.defineProperty(globalThis, "localStorage", descriptor);
    else Reflect.deleteProperty(globalThis, "localStorage");
  }
});

afterEach(() => queryClient.clear());

const jobProject = { path: "/fixture/game", database_path: "/fixture/game.locust.db", format_id: "renpy", name: "Fixture" };
function projectDataKeys(scope: string) {
  return [
    ["strings", { status: "pending" }, scope], ["strings", { offset: 50 }, scope],
    ["string", "row", scope], ["stats", scope], ["file-stats", scope],
    ["current-project", scope], ["translation-runs", scope], ["injection-status", scope],
    ["validation-issues", scope, "syntax", false, 0], ["validation-summary", scope],
    ["string-history", scope, "row"],
  ];
}

for (const outcome of ["success", "failure", "cancellation"] as const) {
  test(`queue ${outcome} invalidates only the settled job's project data`, async () => {
    h.preflight = { kind: "extract" };
    const own = projectDataKeys(draftProjectKey(jobProject));
    // Same game folder, separate database: matching by path would corrupt this cache.
    const other = projectDataKeys(draftProjectKey({ ...jobProject, database_path: "/fixture/other.locust.db" }));
    h.onJob = () => {
      for (const key of [...own, ...other]) queryClient.setQueryData(key, "cached");
      if (outcome === "cancellation") queue.getState().cancelQueue();
    };
    if (outcome === "failure") h.jobError = "partial write before failure";
    queue.getState().addItem(jobProject.path);
    await queue.getState().startQueue();
    assert.equal(queue.getState().items[0].status, outcome === "success" ? "done" : outcome === "failure" ? "error" : "cancelled");
    for (const key of own) assert.equal(queryClient.getQueryState(key)?.isInvalidated, true, JSON.stringify(key));
    for (const key of other) assert.equal(queryClient.getQueryState(key)?.isInvalidated, false, JSON.stringify(key));
  });
}

test("queue marks a non-open job project stale without fetching its active queries", async () => {
  h.preflight = { kind: "extract" };
  const key = ["stats", draftProjectKey(jobProject)];
  let reads = 0;
  let unsubscribe = () => {};
  h.onJob = () => {
    project.setState({ project: { ...jobProject, database_path: "/fixture/other.locust.db" } });
    queryClient.setQueryData(key, "cached");
    const observer = new QueryObserver(queryClient, { queryKey: key, staleTime: Infinity,
      queryFn: async () => { reads++; return "wrong live project"; } });
    unsubscribe = observer.subscribe(() => {});
  };
  try {
    queue.getState().addItem(jobProject.path);
    await queue.getState().startQueue();
    assert.equal(queryClient.getQueryState(key)?.isInvalidated, true);
    assert.equal(reads, 0);
    assert.equal(queryClient.getQueryData(key), "cached");
  } finally { unsubscribe(); }
});

for (const outcome of ["success", "failure"] as const) {
  test(`queue awaits the open project's active refetch before opening a different project (${outcome})`, async () => {
    h.preflight = { kind: "extract" };
    const key = ["stats", draftProjectKey(jobProject)];
    let release = () => {};
    let unsubscribe = () => {};
    let reads = 0;
    h.onJob = () => {
      h.onJob = () => {};
      queryClient.setQueryData(key, "cached");
      const observer = new QueryObserver(queryClient, { queryKey: key, staleTime: Infinity,
        queryFn: async () => {
          reads++;
          await new Promise<void>(resolve => { release = resolve; });
          assert.equal(project.getState().project?.path, jobProject.path);
          return "refreshed";
        } });
      unsubscribe = observer.subscribe(() => {});
    };
    if (outcome === "failure") h.jobError = "partial write before failure";
    queue.getState().addItem(jobProject.path);
    queue.getState().addItem("/fixture/next");
    const running = queue.getState().startQueue();
    try {
      for (let i = 0; i < 100 && !reads && queue.getState().isRunning; i++) {
        await new Promise<void>(resolve => setImmediate(resolve));
      }
      assert.equal(reads, 1, "settlement starts the active refetch");
      assert.deepEqual(h.openedPaths, [jobProject.path], "the backend must still serve the settled project");
      assert.equal(queue.getState().isRunning, true);
    } finally { release(); await running; unsubscribe(); }
    assert.deepEqual(h.openedPaths, [jobProject.path, "/fixture/next"]);
  });
}


test("queue cancels A's paused refresh before B opens and reconnects", async () => {
  h.preflight = { kind: "extract" };
  const nextProject = { ...jobProject, path: "/fixture/next", database_path: "/fixture/next.locust.db" };
  const families = ["validation-summary", "file-stats", "string-history"];
  const keys = (scope: string) => families.map(family => [family, scope]);
  const own = keys(draftProjectKey(jobProject));
  const next = keys(draftProjectKey(nextProject));
  const reads: string[] = [];
  const contaminated: unknown[] = [];
  let paused = false;
  let unsubscribeA: (() => void)[] = [];
  const unsubscribeB: (() => void)[] = [];
  const stopTracking = queryClient.getQueryCache().subscribe(event => {
    if (event.query.queryKey[1] !== draftProjectKey(jobProject)) return;
    if (event.query.state.fetchStatus === "paused") paused = true;
    if (event.query.state.data === nextProject.path) contaminated.push(event.query.queryKey);
  });
  queryClient.mount();
  h.onJob = () => {
    if (h.openedPaths.length === 1) {
      for (const key of own) {
        queryClient.setQueryData(key, jobProject.path);
        const observer = new QueryObserver(queryClient, { queryKey: key, staleTime: Infinity,
          queryFn: async () => {
            const backendPath = h.openedPaths[h.openedPaths.length - 1];
            reads.push(`A:${backendPath}`);
            return backendPath;
          } });
        unsubscribeA.push(observer.subscribe(() => {}));
      }
      onlineManager.setOnline(false);
    } else {
      // Model the view detaching A's observers after the backend opens B.
      unsubscribeA.forEach(unsubscribe => unsubscribe());
      unsubscribeA = [];
      for (const key of next) {
        queryClient.setQueryData(key, "old B data");
        const observer = new QueryObserver(queryClient, { queryKey: key, staleTime: Infinity,
          queryFn: async () => {
            const backendPath = h.openedPaths[h.openedPaths.length - 1];
            reads.push(`B:${backendPath}`);
            return backendPath;
          } });
        unsubscribeB.push(observer.subscribe(() => {}));
      }
      onlineManager.setOnline(true);
    }
  };
  try {
    queue.getState().addItem(jobProject.path);
    queue.getState().addItem(nextProject.path);
    await queue.getState().startQueue();
    await new Promise<void>(resolve => setImmediate(resolve));
    assert.equal(paused, true, "A's settlement refresh must pause while offline");
    assert.deepEqual(h.openedPaths, [jobProject.path, nextProject.path]);
    assert.deepEqual(queue.getState().items.map(item => item.status), ["done", "done"]);
    assert.deepEqual(contaminated, [], "A's cache must never receive B's data");
    assert.ok(reads.every(read => read === `B:${nextProject.path}`), JSON.stringify(reads));
    assert.equal(reads.length, families.length, "B's scoped queries must fetch B's data");
    for (const key of own) {
      assert.equal(queryClient.getQueryData(key), jobProject.path);
      assert.equal(queryClient.getQueryState(key)?.fetchStatus, "idle");
      assert.equal(queryClient.getQueryState(key)?.isInvalidated, true);
    }
    for (const key of next) assert.equal(queryClient.getQueryData(key), nextProject.path);
  } finally {
    stopTracking();
    [...unsubscribeA, ...unsubscribeB].forEach(unsubscribe => unsubscribe());
    queryClient.clear();
    queryClient.unmount();
    onlineManager.setOnline(true);
  }
});


test("live scoped observers cannot read A while B open is pending, and reopening A refetches", async () => {
  h.preflight = { kind: "extract" };
  const nextProject = { ...jobProject, path: "/fixture/next", database_path: "/fixture/next.locust.db" };
  const aKeys = projectDataKeys(draftProjectKey(jobProject));
  const bKeys = projectDataKeys(draftProjectKey(nextProject));
  const reads: string[] = [];
  const observers: (() => void)[] = [];
  let releaseOpen = () => {};
  let releaseRead = () => {};
  let openingB = false;
  let paused = false;
  const observe = (key: unknown[], label: string, initial: string) => {
    queryClient.setQueryData(key, initial);
    const scope = String(key[key[0] === "strings" || key[0] === "string" ? 2 : 1]);
    const options = { queryKey: key, staleTime: Infinity, enabled: projectScopedQueryEnabled(scope),
      queryFn: async () => {
        const backendPath = h.openedPaths[h.openedPaths.length - 1];
        reads.push(`${label}:${backendPath}`);
        if (label === "A" && reads.length === 1) {
          await new Promise<void>(resolve => { releaseRead = resolve; });
        }
        return backendPath;
      } };
    const observer = new QueryObserver(queryClient, options);
    observers.push(observer.subscribe(() => {}));
    observers.push(project.subscribe(() => observer.setOptions({ ...options, enabled: projectScopedQueryEnabled(scope) })));
    return observer;
  };
  const stopTracking = queryClient.getQueryCache().subscribe(event => {
    if (event.query.state.fetchStatus === "paused") paused = true;
  });
  h.onJob = () => {
    if (h.openedPaths.length !== 1) return;
    const active = aKeys.map(key => observe(key, "A", jobProject.path));
    void active[0].refetch();
    onlineManager.setOnline(false);
  };
  h.onOpen = async path => {
    if (path !== nextProject.path) return;
    assert.equal(project.getState().projectTransitionInProgress, true);
    assert.equal(project.getState().confirmedOpenProjectKey, draftProjectKey(jobProject));
    openingB = true;
    await new Promise<void>(resolve => { releaseOpen = resolve; });
  };
  queryClient.mount();
  queue.getState().addItem(jobProject.path);
  queue.getState().addItem(nextProject.path);
  const running = queue.getState().startQueue();
  try {
    for (let i = 0; i < 100 && !openingB; i++) await new Promise<void>(resolve => setImmediate(resolve));
    assert.equal(openingB, true);
    assert.equal(paused, true, "A's settlement refresh paused offline");
    bKeys.forEach(key => observe(key, "B", "old B"));
    await queryClient.invalidateQueries({ predicate: q => bKeys.some(key => JSON.stringify(key) === JSON.stringify(q.queryKey)), refetchType: "none" });
    const beforeReconnect = reads.slice();
    onlineManager.setOnline(true);
    focusManager.setFocused(false);
    focusManager.setFocused(true);
    await new Promise<void>(resolve => setImmediate(resolve));
    await queryClient.invalidateQueries({ predicate: q => aKeys.some(key => JSON.stringify(key) === JSON.stringify(q.queryKey)) });
    assert.deepEqual(reads, beforeReconnect, "reconnect during B's RPC must issue no scoped reads");
    for (const key of aKeys) assert.equal(queryClient.getQueryData(key), jobProject.path);
    releaseRead(); releaseOpen();
    await running;
    assert.equal(project.getState().projectTransitionInProgress, false);
    assert.equal(project.getState().confirmedOpenProjectKey, draftProjectKey(nextProject));
    assert.ok(reads.some(read => read === `B:${nextProject.path}`));
    for (const key of aKeys) assert.equal(queryClient.getQueryData(key), jobProject.path);
    for (const key of bKeys) assert.equal(queryClient.getQueryData(key), nextProject.path);
    const beforeReopen = reads.length;
    queue.setState({ items: [] });
    queue.getState().addItem(jobProject.path);
    h.onJob = () => {};
    await queue.getState().startQueue();
    assert.ok(reads.slice(beforeReopen).some(read => read === `A:${jobProject.path}`));
    assert.ok(reads.slice(beforeReopen).every(read => read === `A:${jobProject.path}`));
    for (const key of aKeys) assert.equal(queryClient.getQueryData(key), jobProject.path);
  } finally {
    observers.forEach(stop => stop()); stopTracking();
    releaseRead(); releaseOpen(); onlineManager.setOnline(true);
    await running;
    queryClient.unmount();
    focusManager.setFocused(undefined);
  }
});

async function flushQueue() {
  for (let i = 0; i < 20; i++) await new Promise<void>(resolve => setImmediate(resolve));
}
const firstBatch = { type: "batch_completed", seq: 2, completed: 1, total: 3, cost_so_far: 0.1 };
const terminal = { type: "completed", seq: 3, total_translated: 3, total_cost: 0.3, cost_is_complete: true };
function startSocketQueue() {
  h.preflight = { kind: "extract" }; h.manualSockets = true;
  queue.getState().addItem("/fixture/game"); queue.getState().addItem("/fixture/next");
  return queue.getState().startQueue();
}

test("a job that could not start is not reported as lost", async () => {
  h.startError = new ApiError("404: provider not found");
  await startSocketQueue();
  const [item] = queue.getState().items;
  assert.equal(item.status, "error");
  assert.equal(item.error, localizeApiError("provider not found"));
  assert.notEqual(item.error, "provider not found");
});

test("queue reconnect replay keeps ownership and starts the next item only after the real terminal", async ctx => {
  ctx.mock.timers.enable({ apis: ["setTimeout"] });
  const running = startSocketQueue(); await flushQueue();
  const original = JobSocket.instances[0];
  original.emit({ type: "started", seq: 1, total: 3 }); original.emit(firstBatch); original.close();
  await flushQueue();
  assert.equal(queue.getState().activeJobId, "job");
  assert.equal(queue.getState().isRunning, true);
  assert.deepEqual(queue.getState().items.map(i => i.status), ["translating", "pending"]);
  assert.deepEqual(queue.getState().history, []);
  assert.deepEqual(h.openedPaths, ["/fixture/game"]);
  ctx.mock.timers.tick(1000); await flushQueue();
  const replay = JobSocket.instances[1]; assert.ok(replay);
  replay.emit({ type: "started", seq: 1, total: 3 }); replay.emit(firstBatch);
  replay.emit({ ...firstBatch, completed: 99, cost_so_far: 99 });
  assert.equal(queue.getState().items[0].progress.completed, 1);
  assert.equal(queue.getState().items[0].progress.costSoFar, 0.1);
  assert.equal(h.calls.filter(c => c === "translate").length, 1);
  assert.ok(!h.calls.includes("validate"));
  replay.emit(terminal); replay.emit(terminal); original.emit(terminal); await flushQueue();
  assert.deepEqual(h.openedPaths, ["/fixture/game", "/fixture/next"]);
  assert.equal(queue.getState().history.length, 1);
  assert.equal(queue.getState().history[0].costSoFar, 0.3);
  assert.equal(h.calls.filter(c => c === "validate").length, 1);
  assert.equal(h.calls.filter(c => c === "translate").length, 2);
  JobSocket.instances[2].emit(terminal); await running;
  assert.deepEqual(queue.getState().items.map(i => i.status), ["done", "done"]);
  assert.equal(queue.getState().history.length, 2);
  assert.equal(queue.getState().activeJobId, null);
  assert.equal(queue.getState().disconnected, false);
});

for (const action of ["reconnect", "cancel"] as const) {
  test(`exhausted queue retries keep ownership and permit ${action} without starting another job`, async ctx => {
    ctx.mock.timers.enable({ apis: ["setTimeout"] });
    const running = startSocketQueue(); await flushQueue();
    JobSocket.instances[0].emit(firstBatch); JobSocket.instances[0].close();
    for (const delay of [1000, 2000, 4000]) {
      ctx.mock.timers.tick(delay); await flushQueue();
      const socket = JobSocket.instances[JobSocket.instances.length - 1];
      socket.onopen?.(); socket.emit(firstBatch); socket.close(); socket.onclose?.();
    }
    ctx.mock.timers.tick(60_000); await flushQueue();
    assert.equal(JobSocket.instances.length, 4);
    assert.equal(queue.getState().activeJobId, "job");
    assert.equal(queue.getState().disconnected, true);
    assert.equal(queue.getState().items[0].error, null);
    assert.equal(queue.getState().isRunning, true);
    assert.deepEqual(queue.getState().history, []);
    assert.deepEqual(h.openedPaths, ["/fixture/game"]);
    await queue.getState().startQueue();
    queue.getState().retryFailed(); queue.getState().clearCompleted();
    assert.equal(h.calls.filter(c => c === "translate").length, 1);
    if (action === "cancel") {
      queue.getState().cancelQueue(); await flushQueue();
      assert.deepEqual(h.cancelledIds, ["job"]);
      assert.equal(queue.getState().activeJobId, "job", "HTTP cancellation still awaits a terminal frame");
      assert.equal(queue.getState().isRunning, true);
    } else {
      queue.getState().reconnectJob(); queue.getState().reconnectJob(); await flushQueue();
    }
    assert.equal(JobSocket.instances.length, 5);
    JobSocket.instances[4].emit(action === "cancel" ? { type: "failed", seq: 3, error: "cancelled" } : terminal);
    if (action === "reconnect") { await flushQueue(); JobSocket.instances[5].emit(terminal); }
    await running;
    assert.deepEqual(queue.getState().items.map(i => i.status), action === "cancel" ? ["cancelled", "pending"] : ["done", "done"]);
    assert.equal(queue.getState().activeJobId, null);
    assert.equal(queue.getState().disconnected, false);
    assert.equal(queue.getState().history.length, action === "cancel" ? 1 : 2);
  });
}

async function exhaustSocketRetries(timers: { tick: (milliseconds: number) => void }) {
  JobSocket.instances[0].emit(firstBatch); JobSocket.instances[0].close();
  for (const delay of [1000, 2000, 4000]) {
    timers.tick(delay); await flushQueue();
    JobSocket.instances[JobSocket.instances.length - 1].close();
  }
  timers.tick(60_000); await flushQueue();
  assert.equal(JobSocket.instances.length, 4);
  assert.equal(queue.getState().activeJobId, "job");
  assert.equal(queue.getState().disconnected, true);
}

for (const locale of ["en", "es"] as const) {
  for (const response of ["http", "bare", "status-only"] as const) {
    test(`exhausted reconnect then cancel ${response} missing job releases ownership and stops the queue (${locale})`, async ctx => {
      ctx.mock.timers.enable({ apis: ["setTimeout"] });
      setLocale(locale);
      const running = startSocketQueue(); await flushQueue();
      try {
        await exhaustSocketRetries(ctx.mock.timers);
        h.cancelError = response === "bare" ? new Error("job not found")
          : new ApiError(response === "http" ? "404: job not found" : "404: replay unavailable");
        queue.getState().cancelQueue(); await flushQueue();
        assert.deepEqual(h.cancelledIds, ["job"]);
        assert.equal(queue.getState().activeJobId, null);
        assert.equal(queue.getState().disconnected, false);
        assert.equal(queue.getState().isRunning, false);
        assert.equal(queue.getState().cancelRequested, true);
        assert.equal(queue.getState().globalProgress, null);
        assert.deepEqual(queue.getState().items.map(i => i.status), ["error", "pending"]);
        assert.equal(queue.getState().items[0].error, locale === "en"
          ? "The server no longer has this job; it may have finished. Review the project before re-running it."
          : "El servidor ya no tiene este trabajo; es posible que haya terminado. Revise el proyecto antes de volver a ejecutarlo.");
        assert.deepEqual(queue.getState().history.map(entry => entry.status), ["error"]);
        assert.equal(queue.getState().history[0].costSoFar, 0.1);
        assert.deepEqual(h.openedPaths, ["/fixture/game"]);
        assert.equal(h.calls.filter(call => call === "translate").length, 1);
        assert.ok(!h.calls.includes("validate"));
        const finalItem = queue.getState().items[0];
        JobSocket.instances.forEach(socket => socket.emit(terminal));
        queue.getState().reconnectJob(); ctx.mock.timers.tick(60_000); await flushQueue();
        assert.equal(JobSocket.instances.length, 4, "released waits must not reconnect");
        assert.equal(queue.getState().items[0], finalItem, "late terminal frames cannot replace the unknown outcome");
        await running;
      } finally {
        // Also settle the R1 waiter during the RED run so tests remain isolated.
        if (queue.getState().activeJobId) {
          h.cancelError = null; queue.getState().reconnectJob(); await flushQueue();
          JobSocket.instances[JobSocket.instances.length - 1].emit({ type: "failed", error: "cancelled" });
        }
        await running;
      }
    });
  }

  test(`exhausted reconnect then cancel 500 keeps ownership and cancellation available (${locale})`, async ctx => {
    ctx.mock.timers.enable({ apis: ["setTimeout"] });
    setLocale(locale);
    const running = startSocketQueue(); await flushQueue();
    try {
      await exhaustSocketRetries(ctx.mock.timers);
      // A 500 must not release ownership, even if its body mentions the job.
      h.cancelError = new ApiError("500: job not found");
      queue.getState().cancelQueue(); await flushQueue();
      assert.deepEqual(h.cancelledIds, ["job"]);
      assert.equal(queue.getState().activeJobId, "job");
      assert.equal(queue.getState().disconnected, true);
      assert.equal(queue.getState().isRunning, true);
      assert.equal(queue.getState().cancelRequested, true);
      assert.deepEqual(queue.getState().items.map(i => i.status), ["translating", "pending"]);
      assert.equal(queue.getState().items[0].error, null);
      assert.deepEqual(queue.getState().history, []);
      assert.deepEqual(h.openedPaths, ["/fixture/game"]);
      assert.equal(h.calls.filter(call => call === "translate").length, 1);
      assert.equal(JobSocket.instances.length, 4);
      assert.ok(h.logs.some(([level, message]) => level === "error" && message === t("activity.queue.cancelFailed")));
    } finally {
      h.cancelError = null; queue.getState().cancelQueue(); await flushQueue();
      assert.deepEqual(h.cancelledIds, ["job", "job"], "Cancel still targets the owned job after a 500");
      JobSocket.instances[JobSocket.instances.length - 1].emit({ type: "failed", error: "cancelled" });
      await running;
    }
    assert.deepEqual(queue.getState().items.map(i => i.status), ["cancelled", "pending"]);
  });
}


async function withQueueStorage(run: (values: Map<string, string>, block: (value: boolean) => void) => Promise<void>) {
  const descriptor = Object.getOwnPropertyDescriptor(globalThis, "localStorage");
  const values = new Map<string, string>();
  let blocked = false;
  Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
    getItem: (key: string) => values.get(key) ?? null, removeItem: (key: string) => { values.delete(key); },
    setItem(key: string, value: string) { if (blocked) throw new Error("quota"); values.set(key, value); },
  } });
  try { await run(values, value => { blocked = value; }); }
  finally {
    if (descriptor) Object.defineProperty(globalThis, "localStorage", descriptor);
    else Reflect.deleteProperty(globalThis, "localStorage");
  }
}

test("save failure stays visible through runtime changes, queue execution works and retry saves the current queue", async () => {
  await withQueueStorage(async (values, block) => {
    block(true); h.preflight = { kind: "extract" };
    queue.getState().addItem("/fixture/game");
    assert.equal(queue.getState().persistenceError, true);
    queue.getState().setPanelOpen(false); queue.getState().setPanelOpen(true);
    assert.equal(queue.getState().persistenceError, true);
    await queue.getState().startQueue();
    assert.equal(queue.getState().items[0].status, "done");
    assert.equal(queue.getState().persistenceError, true);
    block(false); queue.getState().retrySave();
    assert.equal(queue.getState().persistenceError, false);
    assert.equal(JSON.parse(values.get("locust.queue.v1")!).items[0].status, "done");
  });
});

test("adding work salvages valid entries and preserves damaged original bytes", async () => {
  await withQueueStorage(async values => {
    const raw = JSON.stringify({ version: 1, items: [{ ...startupItem, status: "pending" }, null], translationParams: params, history: [] });
    values.set("locust.queue.v1", raw);
    const { useQueueStore: reloaded } = await import(`./queueStore.ts?damaged=${1}`);
    assert.equal(reloaded.getState().items.length, 1);
    reloaded.getState().addItem("/fixture/new");
    assert.equal(reloaded.getState().items.length, 2);
    assert.ok([...values.entries()].some(([key, value]) => key !== "locust.queue.v1" && value === raw));
    assert.equal(reloaded.getState().recoveryAvailable, true);
  });
});

test("received job id and database identity are saved together before any progress frame", async () => {
  await withQueueStorage(async values => {
    const running = startSocketQueue(); await flushQueue();
    try {
      const saved = JSON.parse(values.get("locust.queue.v1")!);
      assert.deepEqual(saved.activeJob, { jobId: "job", itemId: queue.getState().items[0].id, projectKey: draftProjectKey(jobProject) });
    } finally { queue.getState().cancelQueue(); JobSocket.instances[0].emit(terminal); await running; }
    assert.equal(JSON.parse(values.get("locust.queue.v1")!).activeJob ?? null, null);
  });
});

for (const locale of ["en", "es"] as const) {
  for (const outcome of ["cancel", "complete", "missing-cancel", "missing-connect"] as const) {
    test(`reload reconciles owned job with ${outcome}, preserves project scope and never starts work in ${locale}`, async () => {
      setLocale(locale); h.manualSockets = true;
      await withQueueStorage(async values => {
        const owned = { ...startupItem, projectPath: jobProject.path, formatId: "renpy" };
        const next = { ...owned, id: "next", projectPath: "/next", status: "pending" };
        values.set("locust.queue.v1", JSON.stringify({ version: 1, items: [owned, next], translationParams: params, history: [],
          activeJob: { jobId: "surviving-job", itemId: owned.id, projectKey: draftProjectKey(jobProject) } }));
        const ownKey = ["stats", draftProjectKey(jobProject)];
        const otherKey = ["stats", draftProjectKey(originalProject)];
        queryClient.setQueryData(ownKey, "own"); queryClient.setQueryData(otherKey, "other");
        const { useQueueStore: reloaded } = await import(`./queueStore.ts?reload=${locale}-${outcome}`);
        await flushQueue();
        try {
          assert.equal(reloaded.getState().activeJobId, "surviving-job");
          assert.equal(reloaded.getState().isRunning, true);
          assert.deepEqual(h.connectedIds, ["surviving-job"]);
          assert.equal(h.calls.length, 0);
          JobSocket.instances[0].emit({ type: "string_translated", seq: 1 });
          assert.ok(queryClient.getQueryData(["workflow-last-edit", draftProjectKey(jobProject)]));
          assert.equal(queryClient.getQueryData(["workflow-last-edit", draftProjectKey(originalProject)]), undefined);
          reloaded.getState().retryFailed(); await reloaded.getState().startQueue();
          assert.ok(!h.calls.includes("translate"));
          if (outcome.includes("missing")) {
            if (outcome === "missing-cancel") {
              h.cancelError = new ApiError('404: {"error":"job not found"}');
              reloaded.getState().cancelQueue();
            } else JobSocket.instances[0].emit({ type: "failed", error: "404: job not found" });
            await flushQueue();
            assert.equal(reloaded.getState().items[0].error, t("queue.jobOutcomeUnknown"));
            assert.equal(reloaded.getState().items[0].status, "error");
          } else {
            if (outcome === "cancel") {
              JobSocket.instances[0].emit(firstBatch); JobSocket.instances[0].close(); await flushQueue();
              assert.equal(reloaded.getState().disconnected, true);
              reloaded.getState().reconnectJob(); await flushQueue();
              assert.deepEqual(h.connectedIds, ["surviving-job", "surviving-job"]);
              reloaded.getState().cancelQueue(); await flushQueue();
              assert.deepEqual(h.cancelledIds, ["surviving-job"]);
            }
            JobSocket.instances[JobSocket.instances.length - 1].emit(terminal); await flushQueue();
            assert.equal(reloaded.getState().items[0].status, outcome === "cancel" ? "cancelled" : "done");
            assert.equal(reloaded.getState().items[0].error, null);
          }
          assert.equal(reloaded.getState().activeJobId, null);
          assert.equal(reloaded.getState().isRunning, false);
          assert.equal(reloaded.getState().items[1].status, "pending");
          assert.equal(reloaded.getState().history.length, 1);
          assert.ok(![...values.keys()].some(key => key.startsWith("locust.queue.v1.recovery")), "normal terminal transitions must not create damaged backups");
          assert.equal(queryClient.getQueryState(ownKey)?.isInvalidated, true);
          assert.equal(queryClient.getQueryState(otherKey)?.isInvalidated, false);
          assert.ok(!h.calls.includes("translate")); assert.ok(!h.calls.includes("validate"));
          assert.deepEqual(h.openedPaths, []);
        } finally {
          if (reloaded.getState().activeJobId) { h.cancelError = null; reloaded.getState().cancelQueue(); JobSocket.instances[JobSocket.instances.length - 1]?.emit(terminal); await flushQueue(); }
        }
      });
    });
  }
}
