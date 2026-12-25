import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import ts from "typescript";
import PatchApplyTab, { PatchApplyActions } from "./patch/PatchApplyTab";
import PatchPackTab, { PatchPackActions } from "./patch/PatchPackTab";
import ConfirmDialog from "./ConfirmDialog";
import { after, test } from "node:test";
import { registerHooks } from "node:module";
import { renderToStaticMarkup } from "react-dom/server";
import { setLocale, t } from "../lib/i18n/index.ts";
import { localizeApiError } from "../lib/apiError.ts";
import * as a11y from "../lib/modalA11y.ts";
import type { PatchVerifyResult } from "../lib/api.ts";

// As in ResumeProjectDialog.test.tsx: exercise real element callbacks and SSR,
// replacing only React's lifecycle hooks and non-DOM side-effect sinks.
const h = {
  t, a11y, values: [] as unknown[], cursor: 0,
  toasts: [] as unknown[][], logs: [] as unknown[][], apiLogs: [] as unknown[][],
  changed: 0,
  runEffects: false, effectCursor: 0, effectDeps: [] as unknown[][], effects: [] as (() => void | (() => void))[],
  cleanups: [] as (() => void)[], unsubscribed: 0,
  pickerCalls: [] as any[], selectedDirectory: null as string | null,
  a11yOptions: null as null | { open: boolean; ownEscape?: boolean; onClose?: () => void },
  effect(fn: () => void, deps: unknown[]) {
    if (!this.runEffects) return;
    const index = this.effectCursor++;
    const previous = this.effectDeps[index];
    if (!previous || deps.some((dep, i) => !Object.is(dep, previous[i]))) {
      this.effectDeps[index] = deps;
      this.effects.push(fn);
    }
  },
  jobHandlers: null as null | { onProgress(event: any): void; onDone(event: any): void; onError(error: { message: string }): void; onClosed(): void },
  state(initial: unknown) {
    const index = this.cursor++;
    if (!(index in this.values)) this.values[index] = typeof initial === "function" ? initial() : initial;
    return [this.values[index], (value: any) => {
      this.values[index] = typeof value === "function" ? value(this.values[index]) : value;
    }];
  },
  ref(initial: unknown) {
    const index = this.cursor++;
    if (!(index in this.values)) this.values[index] = { current: initial };
    return this.values[index];
  },
};
(globalThis as any).__patchModal = h;
const hooks = registerHooks({
  resolve(specifier, context, nextResolve) {
    if (specifier === "@tauri-apps/plugin-dialog") return { shortCircuit: true, url: `data:text/javascript,${encodeURIComponent("export async function open(options) { const h=globalThis.__patchModal; h.pickerCalls.push(options); return h.selectedDirectory; }")}` };
    if (context.parentURL?.endsWith("/lib/api.ts") && specifier === "../stores/logStore") {
      return { shortCircuit: true, url: `data:text/javascript,${encodeURIComponent("export const addLog=(...args)=>globalThis.__patchModal.apiLogs.push(args);")}` };
    }
    if (context.parentURL?.endsWith("/components/PatchModal.tsx")) {
      const stubs: Record<string, string> = {
        react: `const h=globalThis.__patchModal;export const useState=initial=>h.state(initial);export const useRef=initial=>h.ref(initial);export const useEffect=(fn,deps)=>h.effect(fn,deps);`,
        "../lib/i18n": `export const useT=()=>globalThis.__patchModal.t;`,
        "../stores/toastStore": `export const addToast=(...args)=>globalThis.__patchModal.toasts.push(args);`,
        "../stores/logStore": `export const addLog=(...args)=>globalThis.__patchModal.logs.push(args);`,
        "../lib/ws": `export const subscribeToJob=(_id,handlers)=>{globalThis.__patchModal.jobHandlers=handlers;return ()=>{globalThis.__patchModal.unsubscribed++;};};`,
        "../lib/modalA11y": `const h=globalThis.__patchModal;
          export const MODAL_BACKDROP_CLASS=h.a11y.MODAL_BACKDROP_CLASS;
          export const MODAL_HEADER_CLASS=h.a11y.MODAL_HEADER_CLASS;
          export const MODAL_BODY_CLASS=h.a11y.MODAL_BODY_CLASS;
          export const MODAL_FOOTER_CLASS=h.a11y.MODAL_FOOTER_CLASS;
          export const modalPanelClass=h.a11y.modalPanelClass;
          export const useModalA11y=(options)=>{h.a11yOptions=options;return {dialogRef:{current:null},dialogProps:h.a11y.buildModalDialogProps({titleId:'title'}),titleProps:h.a11y.buildModalTitleProps('title')};};`,
      };
      if (stubs[specifier]) return { url: `data:text/javascript,${encodeURIComponent(stubs[specifier])}`, shortCircuit: true };
    }
    return nextResolve(specifier, context);
  },
});
const calls: { url: string; body: any }[] = [];
let failed = false;
let deferred: (() => void) | null = null;
let deferRollback = false;
let status = "interrupted";
let statusFailed = false;
let applyStartFailed = false;
let activeJob: string | undefined;
let injections: unknown[] = [];
let statusDrift: null | { changed: string[]; missing: string[] } = null;
let deferStatus = false;
let deferredStatus: (() => void) | null = null;
let recordingsEmpty = false;
let statusConflict = false;
let recordedRoot = "/copies/game.pck-es";
let verification: Partial<PatchVerifyResult> = {};
let verificationError: string | null = null;
let report = {
  restored: 2, deleted: 1, baseline: "Pristine", dry_run: true,
  messages: ["preview <message>"], aborted_edited: ["data/user<edit>.txt"], torn_deleted: [] as string[],
};
const originalFetch = globalThis.fetch;
const windowDescriptor = Object.getOwnPropertyDescriptor(globalThis, "window");
Object.defineProperty(globalThis, "window", { configurable: true, value: {
  __TAURI_INTERNALS__: { invoke: async (command: string) => {
    if (command === "get_config") return { default_target_lang: "es" };
    assert.equal(command, "get_server_port");
    return 7842;
  } },
} });
globalThis.fetch = async (url, init) => {
  const path = String(url);
  const body = init?.body ? JSON.parse(String(init.body)) : null;
  calls.push({ url: path, body });
  if (path.endsWith("/patch/rollback")) {
    if (deferRollback) await new Promise<void>(resolve => { deferred = resolve; });
    return new Response(failed ? "cannot preview rollback" : JSON.stringify({ ...report, dry_run: body.dry_run ?? false }), { status: failed ? 500 : 200 });
  }
  if (path.endsWith("/patch/recordings")) return new Response(JSON.stringify(recordingsEmpty ? { languages: [], pristine_languages: [], roots: {} } : { languages: ["es"], pristine_languages: ["es"], roots: { es: recordedRoot } }));
  if (path.endsWith("/config")) return new Response(JSON.stringify({ default_target_lang: "es" }));
  if (path.endsWith("/patch/pack")) return new Response(JSON.stringify({ patch_id: "godot", patch_version: "1", files_packed: 1, size_bytes: 200, tier: "Strict" }));
  if (path.endsWith("/patch/apply")) return new Response(applyStartFailed ? "pre-write refusal" : JSON.stringify({ job_id: "test-job" }), { status: applyStartFailed ? 400 : 200 });
  if (path.endsWith("/patch/status") && statusDrift) return new Response(JSON.stringify({ status: "unknown", patch_id: "first-patch", drift: statusDrift }));
  if (path.endsWith("/patch/status")) {
    if (statusConflict) return new Response("patch backup incomplete: invalid backup manifest", { status: 409 });
    const response = new Response(statusFailed ? "status unavailable" : JSON.stringify({ status, patch_id: "test-patch", active_job: activeJob, injections }), { status: statusFailed ? 500 : 200 });
    if (deferStatus) await new Promise<void>(resolve => { deferredStatus = resolve; });
    return response;
  }
  if (path.endsWith("/patch/verify") && verificationError) return new Response(verificationError, { status: 400 });
  if (path.endsWith("/patch/verify")) return new Response(JSON.stringify({
    outcome: "Clean", tier: "Strict", replaced: ["data/original.txt"], added: [], conflicts: [],
    messages: ["verification retained"], backup_compromised: false, manifest: {}, ...verification,
  }));
  return new Response(JSON.stringify({ status, patch_id: "test-patch" }));
};
const { default: PatchModal } = await import("./PatchModal.tsx");
after(() => {
  hooks.deregister();
  globalThis.fetch = originalFetch;
  if (windowDescriptor) Object.defineProperty(globalThis, "window", windowDescriptor);
  else Reflect.deleteProperty(globalThis, "window");
  Reflect.deleteProperty(globalThis, "__patchModal");
  setLocale("en");
});
function nodes(node: any): any[] {
  if (!node || typeof node !== "object") return [];
  if (Array.isArray(node)) return node.flatMap(nodes);
  if (node.type === PatchApplyTab || node.type === PatchPackTab || node.type === PatchApplyActions || node.type === PatchPackActions) return nodes(node.type(node.props));
  return [node, ...nodes(node.props?.children)];
}
function text(node: any): string {
  if (typeof node === "string") return node;
  if (Array.isArray(node)) return node.map(text).join("");
  return node && typeof node === "object" ? text(node.props?.children) : "";
}
let renderOptions: Partial<Parameters<typeof PatchModal>[0]> = {};
function render() {
  h.cursor = 0; h.effectCursor = 0;
  return PatchModal({ open: true, onClose() {}, defaultGamePath: " /game ", allowPack: false,
    onPatchStateChanged() { h.changed++; }, ...renderOptions });
}
function button(label: string, index = 0) {
  const found = nodes(render()).filter(node => node.type === "button" && text(node).trim() === label)[index];
  assert.ok(found, `missing action: ${label} (${index})`);
  return found;
}
function reset(locale: "en" | "es") {
  setLocale(locale);
  h.values = []; h.changed = 0; h.toasts = []; h.logs = []; h.apiLogs = [];
  recordingsEmpty = false; statusConflict = false;
  calls.length = 0; failed = false; deferRollback = false; deferred = null;
  status = "interrupted"; statusFailed = false; applyStartFailed = false;
  verification = {}; verificationError = null;
  deferStatus = false; deferredStatus = null; h.jobHandlers = null;
  report = { restored: 2, deleted: 1, baseline: "Pristine", dry_run: true,
    messages: ["preview <message>"], aborted_edited: ["data/user<edit>.txt"], torn_deleted: [] };
  render();
}
async function verifyAndInterrupt() {
  const input = nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.zipPlaceholder"));
  input.props.onChange({ target: { value: "/patch.zip" } });
  await button(t("patch.verify")).props.onClick();
  assert.ok(renderToStaticMarkup(render()).includes("verification retained"));
  calls.length = 0; h.toasts = []; h.logs = []; h.changed = 0;
}
for (const locale of ["en", "es"] as const) {
  const previewLabel = locale === "en" ? "Preview rollback" : "Previsualizar reversión";
  test(`${locale} preview sends dry_run and renders counts, messages and edited files without rollback side effects`, async () => {
    reset(locale);
    await verifyAndInterrupt();
    assert.equal(nodes(render()).filter(node => node.type === "button" && text(node).trim() === previewLabel).length, 2);
    await button(previewLabel).props.onClick();
    assert.deepEqual(calls, [{ url: "http://localhost:7842/api/patch/rollback", body: { game_path: "/game", force: false, dry_run: true } }]);
    const html = renderToStaticMarkup(render());
    assert.ok(html.includes(locale === "en" ? "Rollback preview" : "Vista previa de la reversión"), html);
    assert.ok(html.includes(locale === "en" ? "Would restore: 2. Would delete: 1." : "Se restaurarían: 2. Se eliminarían: 1."), html);
    assert.ok(html.includes("preview &lt;message&gt;") && html.includes("data/user&lt;edit&gt;.txt"), html);
    assert.ok(html.includes("verification retained") && html.includes(t("patch.partialWarning")), "preview must preserve verification and interrupted state");
    assert.equal(h.changed, 0);
    assert.deepEqual(h.toasts, [], "preview must not emit real-rollback success/error toasts");
    assert.ok(!h.logs.some(log => log[1] === t("activity.patch.rollback")), "preview must not log a completed rollback");
  });

  test(`${locale} interrupted recovery preview uses the same read-only payload and busy guard`, async () => {
    reset(locale);
    await button(t("patch.refreshStatus")).props.onClick();
    calls.length = 0; h.changed = 0;
    deferRollback = true;
    const pending = button(previewLabel, 1).props.onClick();
    for (let i = 0; !deferred && i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
    assert.ok(deferred);
    assert.equal(button(previewLabel).props.disabled, true);
    assert.equal(button(previewLabel, 1).props.disabled, true);
    assert.equal(button(t("patch.rollback")).props.disabled, true);
    deferred!();
    await pending;
    assert.deepEqual(calls[0].body, { game_path: "/game", force: false, dry_run: true });
    assert.equal(h.changed, 0);
    assert.ok(renderToStaticMarkup(render()).includes(t("patch.partialWarning")));
  });

  test(`${locale} preview errors are visible without clearing verification or refreshing status`, async () => {
    reset(locale);
    await verifyAndInterrupt();
    failed = true;
    await button(previewLabel).props.onClick();
    const html = renderToStaticMarkup(render());
    assert.ok(html.includes("cannot preview rollback"), html);
    assert.ok(html.includes("verification retained") && html.includes(t("patch.partialWarning")), html);
    assert.equal(calls.length, 1);
    assert.equal(h.changed, 0);
    assert.ok(!h.toasts.some(toast => toast[0] === "success"));
  });
}

test("forced preview lists edited deletions and hides the old plan after changing its game/force scope", async () => {
  reset("en");
  const force = nodes(render()).find(node => node.type === "input" && node.props.type === "checkbox");
  force.props.onChange({ target: { checked: true } });
  report.aborted_edited = [];
  report.torn_deleted = ["data/forced.txt"];
  await button("Preview rollback").props.onClick();
  assert.deepEqual(calls[0].body, { game_path: "/game", force: true, dry_run: true });
  assert.ok(renderToStaticMarkup(render()).includes("data/forced.txt"));
  force.props.onChange({ target: { checked: false } });
  assert.ok(!renderToStaticMarkup(render()).includes("data/forced.txt"), "a changed Force option invalidates the displayed preview");
  force.props.onChange({ target: { checked: true } });
  const game = nodes(render()).find(node => node.type === "input" && node.props.value === " /game ");
  game.props.onChange({ target: { value: "/other-game" } });
  assert.ok(!renderToStaticMarkup(render()).includes("data/forced.txt"), "a plan must not be shown for another game");
});

test("preview preserves a completed apply result alongside verification", async () => {
  reset("en");
  await verifyAndInterrupt();
  await button(t("patch.applyBtn")).props.onClick();
  assert.ok(h.jobHandlers);
  h.jobHandlers.onDone({ report: {
    patch_id: "apply-result", patch_version: "1", replaced: 2, added: 1,
    baseline: "Pristine", dry_run: false, forced: false, user_edits_overwritten: [], messages: [],
  } });
  for (let i = 0; button(t("patch.applyBtn")).props.disabled && i < 20; i++) {
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.equal(button(t("patch.applyBtn")).props.disabled, false);
  const appliedLabel = t("patch.applied", { id: "apply-result", version: "1" });
  assert.ok(renderToStaticMarkup(render()).includes(appliedLabel));
  calls.length = 0; h.toasts = []; h.changed = 0;
  await button("Preview rollback").props.onClick();
  const html = renderToStaticMarkup(render());
  assert.ok(html.includes(appliedLabel) && html.includes("verification retained"), html);
  assert.equal(calls.length, 1);
  assert.equal(h.changed, 0);
  assert.deepEqual(h.toasts, []);
});

test("a successful preview does not clear the modal's recovery warning after an apply error", async () => {
  reset("en");
  await verifyAndInterrupt();
  await button(t("patch.applyBtn")).props.onClick();
  assert.ok(h.jobHandlers);
  status = "interrupted"; // Recovery follows the refreshed backend journal.
  h.jobHandlers.onError(new Error("partial apply"));
  for (let i = 0; button(t("patch.applyBtn")).props.disabled && i < 20; i++) {
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.equal(button(t("patch.applyBtn")).props.disabled, false);
  assert.ok(renderToStaticMarkup(render()).includes(t("patch.partialWarning")));
  calls.length = 0; h.toasts = []; h.changed = 0;
  report.aborted_edited = [];
  await button("Preview rollback", 1).props.onClick();
  assert.ok(renderToStaticMarkup(render()).includes(t("patch.partialWarning")));
  assert.equal(calls.length, 1);
  assert.equal(h.changed, 0);
  assert.deepEqual(h.toasts, []);
});

function selectSource() {
  nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.zipPlaceholder"))
    .props.onChange({ target: { value: "/patch.zip" } });
}

for (const locale of ["en", "es"] as const) {
  test(`${locale} verification conflicts produce a localized warning, escaped files and collapsed diagnostics`, async () => {
    reset(locale); selectSource(); status = "not_patched";
    const path = "data/<script>alert(1)</script>.txt";
    verification = {
      outcome: `Mismatch([FileMismatch { path: ${JSON.stringify(path)}, expected: "present", found: "absent" }])`,
      conflicts: [path, path], messages: ["raw <diagnostic>"],
    };
    await button(t("patch.verify")).props.onClick();
    const summary = locale === "en" ? "Verification found 1 conflicting file."
      : "La verificación encontró 1 archivo en conflicto.";
    assert.deepEqual(h.toasts, [["warning", summary]]);
    assert.equal(h.logs[0][0], "warning");
    assert.equal(h.logs[0][1], summary);
    assert.ok(String(h.logs[0][2]).includes(verification.outcome!));
    const tree = render();
    const details = nodes(tree).find(node => node.type === "details" && text(node).includes("raw <diagnostic>"));
    assert.ok(details, "raw messages must be confined to technical details");
    assert.ok(!details.props.open, "technical details must start collapsed");
    assert.equal(text(nodes(details).find(node => node.type === "summary")), locale === "en" ? "Technical details" : "Detalles técnicos");
    assert.ok(text(details).includes(verification.outcome!));
    const visible = nodes(tree).filter(node => node.type === "li");
    assert.equal(visible.filter(node => text(node).includes(path)).length, 1);
    assert.ok(text(visible).includes(locale === "en" ? "Required file is missing" : "Falta un archivo necesario"));
    const html = renderToStaticMarkup(tree);
    assert.ok(html.includes("data/&lt;script&gt;alert(1)&lt;/script&gt;.txt"));
    assert.ok(!html.includes("<script>"));
    assert.ok(html.includes(summary));
    const panel = nodes(tree).find(node => node.props?.className?.includes("border-warning") && text(node).includes(summary));
    assert.ok(panel, "warning results need warning styling");
  });

  test(`${locale} not_patched status renders its localized label`, async () => {
    reset(locale); status = "not_patched";
    await button(t("patch.refreshStatus")).props.onClick();
    const html = renderToStaticMarkup(render());
    const label = locale === "en" ? "No patch applied" : "Sin parche aplicado";
    assert.ok(html.includes(t("patch.status", { status: label })));
    assert.ok(!html.includes("not_patched"));
  });

  for (const [outcome, backup_compromised, level, key] of [
    ["Clean", false, "success", "patch.verify.clean"],
    ["FutureOutcome", false, "warning", "patch.verify.unknown"],
    ['DowngradeBlocked { installed: "2", incoming: "1" }', false, "warning", "patch.verify.downgrade"],
    ["Interrupted", false, "error", "patch.verify.interrupted"],
    ["Clean", true, "error", "patch.verify.backupCompromised"],
  ] as const) test(`${locale} verification ${outcome} backup_compromised=${backup_compromised} uses matching toast, log and panel severity`, async () => {
    reset(locale); selectSource(); status = "not_patched";
    verification = { outcome, backup_compromised };
    await button(t("patch.verify")).props.onClick();
    assert.deepEqual(h.toasts, [[level, t(key)]]);
    assert.equal(h.logs[0][0], level === "success" ? "info" : level);
    assert.equal(h.logs[0][1], t(key));
    assert.ok(nodes(render()).some(node => node.props?.className?.includes(level === "error" ? "border-danger" : level === "warning" ? "border-warning" : "border-border") && text(node).includes(t(key))));
  });
}
function selectGame(path: string) {
  nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.placeholder.game"))
    .props.onChange({ target: { value: path } });
}
async function settleApply() {
  for (let i = 0; button(t("patch.applyBtn")).props.disabled && i < 30; i++) {
    await new Promise(resolve => setTimeout(resolve, 0));
  }
  assert.equal(button(t("patch.applyBtn")).props.disabled, false);
}
for (const locale of ["en", "es"] as const) {
  const raw = "patch URL redirects to a private network address; download refused";
  const localized = locale === "en"
    ? "The patch URL redirects to a private network address. Download refused."
    : "La URL del parche redirige a una dirección de red privada. Se rechazó la descarga.";

  function assertErrorDetails(message: string, technical: string, level = "error") {
    const tree = render();
    assert.ok(nodes(tree).some(node => node.type === "pre" && text(node) === message), "the dialog must show the localized error");
    const details = nodes(tree).find(node => node.type === "details" && text(node).includes(technical));
    assert.ok(details, "the original error must remain available as technical detail");
    assert.ok(!details.props.open, "technical details must start collapsed");
    assert.equal(text(nodes(details).find(node => node.type === "summary")), t("patch.technicalDetails"));
    assert.deepEqual(h.toasts, [[level, message]]);
    assert.deepEqual(h.logs, [["error", message, technical, "patch"]]);
  }

  for (const partial of [false, true]) test(`${locale} streamed Apply errors localize dialog, toast and activity log while retaining raw details (partial=${partial})`, async () => {
    reset(locale); selectSource(); status = partial ? "interrupted" : "not_patched";
    await button(t("patch.applyBtn")).props.onClick();
    assert.ok(h.jobHandlers);
    h.jobHandlers.onError({ message: raw });
    await settleApply();
    const message = t(partial ? "patch.toast.applyFailedPartial" : "patch.toast.applyFailed", { error: localized });
    assertErrorDetails(message, raw, partial ? "warning" : "error");
    assertRecovery(partial);
  });

  test(`${locale} Verify HTTP errors retain localized guidance and original technical details`, async () => {
    reset(locale); selectSource(); verificationError = raw;
    await button(t("patch.verify")).props.onClick();
    const message = t("patch.toast.verifyFailed", { error: localized });
    assertErrorDetails(message, `400: ${raw}`);
    assert.equal(h.apiLogs[0][2], raw);
  });
}

function assertRecovery(expected: boolean) {
  const html = renderToStaticMarkup(render());
  assert.equal(html.includes(t("patch.partialWarning")), expected);
  assert.equal(html.includes(t("patch.rollbackNow")), expected);
}
for (const locale of ["en", "es"] as const) {
  for (const terminal of ["job error", "stream loss", "start refusal"] as const) {
    test(`${locale} ${terminal} before writes refreshes status without partial warning or rollback prompt`, async () => {
      reset(locale); selectSource();
      // A stale interrupted status must be replaced by the post-failure status.
      await button(t("patch.refreshStatus")).props.onClick();
      status = "not_patched";
      calls.length = 0;
      applyStartFailed = terminal === "start refusal";
      await button(t("patch.applyBtn")).props.onClick();
      if (terminal === "job error") h.jobHandlers!.onError({ message: "pre-write refusal" });
      if (terminal === "stream loss") h.jobHandlers!.onClosed();
      await settleApply();
      assert.deepEqual(calls.filter(call => call.url.endsWith("/patch/status")).map(call => call.body), [{ game_path: "/game" }]);
      assertRecovery(false);
      assert.ok(!h.toasts.some(([, message]) => String(message).includes(t("patch.toast.applyFailedPartial", { error: "pre-write refusal" }))));
      assert.ok(!h.toasts.some(([level]) => level === "success"));
    });
  }
  for (const partial of [false, true]) {
    test(`${locale} cancellation shows recovery only for refreshed interrupted status (partial=${partial})`, async () => {
      reset(locale); selectSource();
      status = partial ? "interrupted" : "not_patched";
      await button(t("patch.applyBtn")).props.onClick();
      await button(t("patch.cancelApply")).props.onClick();
      h.toasts = []; h.logs = [];
      h.jobHandlers!.onError({ message: "cancelled" });
      await settleApply();
      assert.deepEqual(calls.filter(call => call.url.endsWith("/patch/status")).map(call => call.body), [{ game_path: "/game" }]);
      assertRecovery(partial);
      const message = partial ? t("patch.toast.applyCancelled") : locale === "en"
        ? "Apply cancelled. Patch status does not report a partial application."
        : "Aplicación cancelada. El estado del parche no indica una aplicación parcial.";
      assert.deepEqual(h.toasts, [["warning", message]]);
      assert.equal(h.logs.some(([, title]) => title === t("activity.patch.cancelledPartial")), partial);
    });
  }
  for (const terminal of ["job error", "stream loss", "start refusal", "cancelled"] as const) {
    for (const lookupFails of [false, true]) {
      test(`${locale} ${terminal} reports state unknown when ${lookupFails ? "status lookup fails" : "backend status is unknown"}`, async () => {
        reset(locale); selectSource();
        await button(t("patch.refreshStatus")).props.onClick();
        statusFailed = lookupFails; status = "unknown";
        applyStartFailed = terminal === "start refusal";
        await button(t("patch.applyBtn")).props.onClick();
        if (terminal === "cancelled") await button(t("patch.cancelApply")).props.onClick();
        if (terminal !== "start refusal") { h.toasts = []; h.logs = []; }
        if (terminal === "stream loss") h.jobHandlers!.onClosed();
        if (terminal === "job error" || terminal === "cancelled") h.jobHandlers!.onError({ message: "apply stopped" });
        await settleApply();
        const message = locale === "en" ? "Game state unknown. Check patch status before continuing."
          : "Estado del juego desconocido. Compruebe el estado del parche antes de continuar.";
        assert.ok(renderToStaticMarkup(render()).includes(message));
        assertRecovery(false);
        assert.ok(h.toasts.some(([, text]) => String(text).includes(message)));
        assert.ok(!h.toasts.some(([level]) => level === "success"));
        assert.ok(!h.logs.some(([, title]) => title === t("activity.patch.cancelledPartial")));
      });
    }
  }
}

test("status recorded for game A is ignored after selecting game B", async () => {
  reset("en");
  await button(t("patch.refreshStatus")).props.onClick();
  assertRecovery(true);
  selectGame("/other-game");
  assertRecovery(false);
  assert.ok(!renderToStaticMarkup(render()).includes(t("patch.interrupted", { id: "test-patch" })));
});

test("an in-flight status response for game A cannot supply recovery for game B", async () => {
  reset("en");
  deferStatus = true;
  const pending = button(t("patch.refreshStatus")).props.onClick();
  for (let i = 0; !deferredStatus && i < 20; i++) await new Promise(resolve => setTimeout(resolve, 0));
  assert.ok(deferredStatus);
  selectGame("/other-game");
  deferredStatus!(); await pending;
  assertRecovery(false);
  selectGame("/game");
  assertRecovery(true);
});

test("apply interruption refreshes its original game and hides its recovery message on another game", async () => {
  reset("en"); selectSource();
  await button(t("patch.applyBtn")).props.onClick();
  selectGame("/other-game");
  calls.length = 0;
  h.jobHandlers!.onError({ message: "apply stopped" });
  await settleApply();
  assert.deepEqual(calls.filter(call => call.url.endsWith("/patch/status")).map(call => call.body), [{ game_path: "/game" }]);
  assertRecovery(false);
  assert.ok(!renderToStaticMarkup(render()).includes("apply stopped"));
  selectGame("/game");
  assertRecovery(true);
});

test("the result of a check belongs to its patch and its game", async () => {
  reset("en"); selectSource();
  await button(t("patch.verify")).props.onClick();
  const shown = () => renderToStaticMarkup(render()).includes("verification retained");
  assert.ok(shown());
  selectGame("/other-game");
  assert.ok(!shown());
  selectGame("/game");
  assert.ok(shown());
  const zip = nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.zipPlaceholder"));
  zip.props.onChange({ target: { value: "/another.zip" } });
  assert.ok(!shown());
});

test("an install that still runs is shown again instead of offering a rollback", async () => {
  reset("en"); selectSource();
  activeJob = "live";
  try {
    await button(t("patch.refreshStatus")).props.onClick();
    assertRecovery(false);
    h.jobHandlers!.onProgress({ current: 3, total: 9, path: "data/a.json", phase: "" });
    assert.ok(renderToStaticMarkup(render()).includes(t("patch.progress.counts", { current: 3, total: 9 })));
    assert.ok(button(t("patch.cancelApply")));
    // The stream is lost while the server goes on.
    h.jobHandlers!.onClosed();
    await settleApply();
    assertRecovery(false);
    assert.ok(renderToStaticMarkup(render()).includes(t("patch.stillInstalling")));
    const lost = h.jobHandlers;
    await button(t("patch.refreshStatus")).props.onClick();
    assert.notEqual(h.jobHandlers, lost);
    activeJob = undefined; status = "patched";
    h.jobHandlers!.onDone({ report: {
      patch_id: "late", patch_version: "1", replaced: 2, added: 1,
      baseline: "Pristine", dry_run: false, forced: false, user_edits_overwritten: [], messages: [],
    } });
    await settleApply();
    assert.ok(renderToStaticMarkup(render()).includes(t("patch.applied", { id: "late", version: "1" })));
  } finally { activeJob = undefined; }
});

test("a page that is opened again shows the install, and its end is reported once", async () => {
  reset("en"); selectSource();
  await button(t("patch.applyBtn")).props.onClick();
  const left = h.jobHandlers!;
  h.values = []; h.runEffects = true; h.effectDeps = []; h.effects = [];
  try {
    await flushEffects();
    assert.notEqual(h.jobHandlers, left);
    assert.ok(button(t("patch.cancelApply")));
    status = "not_patched";
    for (const handlers of [left, h.jobHandlers!]) handlers.onError({ message: "patch apply interrupted — run rollback first: cancelled" });
    await flushEffects();
    assert.deepEqual(h.toasts, [["warning", t("patch.toast.applyCancelledSafe")]]);
    assert.equal(h.logs.length, 1);
  } finally { h.runEffects = false; h.effects = []; h.effectDeps = []; }
});

test("a lost connection during the first copies is no unknown state", async () => {
  reset("en"); selectSource();
  await button(t("patch.applyBtn")).props.onClick();
  activeJob = "test-job"; status = "unknown";
  h.jobHandlers!.onClosed();
  await settleApply();
  activeJob = undefined;
  assert.deepEqual(h.toasts, [["warning", t("patch.stillInstalling")]]);
});

test("a second install is refused, and the first one is shown", async () => {
  reset("en"); selectSource();
  activeJob = "live"; applyStartFailed = true;
  try {
    await button(t("patch.applyBtn")).props.onClick();
    assertRecovery(false);
    assert.ok(button(t("patch.cancelApply")));
  } finally { activeJob = undefined; }
});

test("a rollback without a patch says that nothing was undone", async () => {
  for (const translated of [false, true]) {
    reset("en");
    status = "not_patched";
    injections = translated ? [{ transaction_id: "one", mode: "direct" }] : [];
    report = { restored: 0, deleted: 0, baseline: null as any, dry_run: false, messages: ["not patched"], aborted_edited: [], torn_deleted: [] };
    button(t("patch.rollback")).props.onClick();
    await rollbackConfirm().props.onConfirm();
    assert.deepEqual(h.toasts, [translated
      ? ["warning", t("patch.toast.rollbackInjection")] : ["info", t("patch.toast.rollbackNothing")]]);
  }
  injections = [];
});

test("a check of an installed patch warns when an update replaced its files", async () => {
  reset("en"); selectSource();
  statusDrift = { changed: ["data/a.json"], missing: [] };
  verification = { outcome: "AlreadyApplied" as any };
  try {
    await button(t("patch.verify")).props.onClick();
    assert.deepEqual(h.toasts, [["warning", t("patch.drift", { id: "first-patch", count: 1 })]]);
  } finally { statusDrift = null; }
});

for (const locale of ["en", "es"] as const) test(`${locale} status names the files that changed after the patch was installed`, () => {
  setLocale(locale);
  const drift = { changed: ["data/a.json", "data/b.json"], missing: ["data/c.json"] };
  const tab = (value: object) => nodes(PatchApplyTab({
    t, status: { status: "unknown", patch_id: "test-patch", ...value }, patchValue: (text: string) => text,
    verify: null, preview: null, applyResult: null, resolvedSource: null, zipPath: "", zipUrl: "",
  } as any)).map(node => [node.props?.children].flat(Infinity).filter(child => typeof child === "string").join("")).join("\n");
  const shown = tab({ drift });
  assert.ok(shown.includes(t("patch.drift", { id: "test-patch", count: 3 })), shown);
  for (const path of [...drift.changed, ...drift.missing]) assert.ok(shown.includes(path), path);
  assert.equal(tab({}).includes("test-patch"), false);
  setLocale("en");
});

test("a refused patch says why when files of the installed one changed", async () => {
  reset("en"); selectSource();
  statusDrift = { changed: ["data/a.json"], missing: [] };
  await button(t("patch.applyBtn")).props.onClick();
  h.jobHandlers!.onError({ message: "patch verification failed: (patch_id): expected first-patch, found second-patch" });
  await settleApply();
  statusDrift = null;
  const shown = h.toasts.map(([, message]) => String(message)).join();
  assert.match(shown, /Another patch is installed \(first-patch\)/);
  assert.equal(shown.includes(t("patch.stateUnknown")), false);
});

for (const locale of ["en", "es"] as const) test(`${locale} undo says when a compiled script stays`, async () => {
  reset(locale);
  report = { ...report, aborted_edited: [], messages: [
    "restored to verified pristine",
    "game/tl/es/a.rpyc is still there without its script. Delete it if the translation still shows, unless your copy of the game came with it.",
    "could not remove game/tl/es/b.rpyc: denied",
    "removed game/tl/es/c.rpyc, compiled by the game from the patch",
  ] };
  button(t("patch.rollback")).props.onClick();
  await rollbackConfirm().props.onConfirm();
  assert.deepEqual(h.toasts.map(([kind]) => kind), ["success", "warning"]);
  assert.equal(h.toasts[1][1], t("patch.toast.rollbackLeft", { files: "game/tl/es/a.rpyc, game/tl/es/b.rpyc" }));
  h.toasts = [];
  report = { ...report, messages: ["a", "b", "c", "d", "e"].map(name => `${name}.rpyc is still there without its script. Delete it.`) };
  button(t("patch.rollback")).props.onClick();
  await rollbackConfirm().props.onConfirm();
  assert.equal(h.toasts[1][1], t("patch.toast.rollbackLeft", { files: "a.rpyc, b.rpyc, c.rpyc (+2)" }));
  setLocale("en");
});

function rollbackConfirm() {
  const dialog = nodes(render()).find(node => node.type === ConfirmDialog);
  assert.ok(dialog, "the rollback confirmation is rendered");
  return dialog;
}

for (const recovery of [false, true]) test(`${recovery ? "recovery" : "regular"} real rollback still omits dry_run and resets verification, refreshes status and reports success`, async () => {
  reset("en");
  await verifyAndInterrupt();
  report.aborted_edited = [];
  button(t(recovery ? "patch.rollbackNow" : "patch.rollback")).props.onClick();
  assert.deepEqual(calls, [], "rollback waits for the destructive confirmation");
  await rollbackConfirm().props.onConfirm();
  assert.deepEqual(calls, [
    { url: "http://localhost:7842/api/patch/rollback", body: { game_path: "/game", force: false } },
    { url: "http://localhost:7842/api/patch/status", body: { game_path: "/game" } },
  ]);
  assert.equal(h.changed, 1);
  assert.ok(h.toasts.some(toast => toast[0] === "success" && toast[1] === t("patch.toast.rollback", { restored: 2, deleted: 1 })));
  assert.ok(!renderToStaticMarkup(render()).includes("verification retained"));
  assert.equal(rollbackConfirm().props.open, false, "the confirmation closes once rollback runs");
});

for (const locale of ["en", "es"] as const) test(`${locale} Rollback is disabled without a game path and runs only after a destructive confirmation`, async () => {
  reset(locale);
  report.aborted_edited = [];
  selectGame("  ");
  assert.equal(button(t("patch.rollback")).props.disabled, true, "no game path, no rollback");
  selectGame("/game");
  assert.equal(button(t("patch.rollback")).props.disabled, false);
  assert.equal(rollbackConfirm().props.open, false);
  button(t("patch.rollback")).props.onClick();
  let dialog = rollbackConfirm();
  assert.equal(dialog.props.open, true);
  assert.equal(dialog.props.destructive, true);
  assert.equal(dialog.props.confirmLabel, t("patch.rollback"));
  assert.equal(dialog.props.title, t("patch.rollbackConfirm.title"));
  assert.equal(dialog.props.message, t("patch.rollbackConfirm.message", { path: "/game" }));
  dialog.props.onCancel();
  assert.equal(rollbackConfirm().props.open, false);
  assert.deepEqual(calls, [], "cancelling the confirmation changes nothing");
  assert.deepEqual(h.toasts, []);
  const force = nodes(render()).find(node => node.type === "input" && node.props.type === "checkbox");
  force.props.onChange({ target: { checked: true } });
  button(t("patch.rollback")).props.onClick();
  dialog = rollbackConfirm();
  assert.equal(dialog.props.message, t("patch.rollbackConfirm.forceMessage", { path: "/game" }));
  await dialog.props.onConfirm();
  assert.deepEqual(calls[0], { url: "http://localhost:7842/api/patch/rollback", body: { game_path: "/game", force: true } });
  assert.equal(rollbackConfirm().props.open, false);
});

for (const locale of ["en", "es"] as const) test(`${locale} Rollback is outlined in normal and recovery states with unchanged action guards`, () => {
  reset(locale);
  const applyTab = (node: any): any => {
    if (!node || typeof node !== "object") return undefined;
    if (Array.isArray(node)) return node.map(applyTab).find(Boolean);
    return node.type === PatchApplyTab ? node : applyTab(node.props?.children);
  };
  const props = applyTab(render()).props;
  for (const loading of [false, true]) for (const applying of [false, true]) {
    for (const gamePath of ["", " /game "]) for (const sourceOk of [false, true]) {
      for (const showPartialWarning of [false, true]) {
        const tree = PatchApplyActions({ ...props, loading, applying, gamePath, sourceOk,
          canVerifyApply: Boolean(gamePath.trim()) && sourceOk, showPartialWarning });
        const action = (key: Parameters<typeof t>[0]) => nodes(tree).find(node => node.type === "button" && text(node).trim() === t(key));
        const rollback = action("patch.rollback");
        assert.equal(rollback.props.disabled, loading || applying || !gamePath.trim());
        assert.equal(rollback.props.onClick, props.handleRollback);
        assert.match(rollback.props.className, /\bborder-warning\b/);
        assert.match(rollback.props.className, /\btext-warning\b/);
        assert.ok(!/(?:^|\s)(?:hover:)?bg-(?:warning|amber|red)/.test(rollback.props.className));
        for (const key of ["patch.applyBtn", "patch.verify"] as const) {
          assert.equal(action(key).props.disabled, loading || applying || !gamePath.trim() || !sourceOk);
        }
        assert.match(action("patch.applyBtn").props.className, /\bbg-accent\b/);
        assert.equal(action("patch.rollbackPreview").props.disabled, loading || applying || !gamePath.trim());
        const recovery = action("patch.rollbackNow");
        assert.equal(Boolean(recovery), !applying && showPartialWarning);
        if (recovery) {
          assert.equal(recovery.props.disabled, loading || !gamePath.trim());
          assert.equal(recovery.props.onClick, props.handleRollback);
        }
      }
    }
  }
});

async function flushEffects() {
  for (let i = 0; i < 8; i++) {
    render();
    for (const effect of h.effects.splice(0)) {
      const cleanup = effect();
      if (cleanup) h.cleanups.push(cleanup);
    }
    await new Promise(resolve => setTimeout(resolve, 0));
  }
}

test("the dialog without a project starts again each time it is opened", async () => {
  reset("en");
  h.values = []; h.runEffects = true; h.effectDeps = [];
  renderOptions = { defaultGamePath: undefined };
  const force = () => nodes(render()).find(node => node.type === "input" && node.props.type === "checkbox");
  try {
    await flushEffects();
    force().props.onChange({ target: { checked: true } });
    assert.equal(force().props.checked, true);
    renderOptions = { defaultGamePath: undefined, open: false };
    await flushEffects();
    renderOptions = { defaultGamePath: undefined };
    await flushEffects();
    assert.equal(force().props.checked, false, "Force belonged to another game");
  } finally {
    h.runEffects = false; h.effects = []; h.effectDeps = []; renderOptions = {};
  }
});

test("Pack starts empty for another game and keeps its fields for the same one", async () => {
  reset("en");
  h.values = []; h.runEffects = true; h.effectDeps = [];
  const options = { defaultGamePath: "/game", initialTab: "pack" as const, allowPack: true };
  renderOptions = options;
  recordedRoot = "/game";
  const values = () => nodes(render()).filter(node => node.type === "input").map(node => node.props.value);
  const field = (label: string) => {
    const box = nodes(render()).find(node => node.type === "label" && text(node).startsWith(label));
    return nodes(box).find(node => node.type === "input");
  };
  try {
    await flushEffects();
    nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.outputPlaceholder"))
      .props.onChange({ target: { value: "/first.zip" } });
    field(t("patch.publish.rjCode")).props.onChange({ target: { value: "RJ123456" } });
    field(t("patch.publish.gameVersion")).props.onChange({ target: { value: "1.2" } });
    await button(t("patch.packBtn"), 1).props.onClick();
    await flushEffects();
    renderOptions = { ...options, open: false };
    await flushEffects();
    renderOptions = options;
    await flushEffects();
    for (const value of ["/first.zip", "RJ123456", "1.2"]) assert.ok(values().includes(value), `same game keeps ${value}`);
    const summary = renderToStaticMarkup(render());

    recordedRoot = "/other";
    renderOptions = { ...options, defaultGamePath: "/other" };
    await flushEffects();
    for (const value of ["/first.zip", "RJ123456", "1.2"]) assert.ok(!values().includes(value), `another game drops ${value}`);
    assert.ok(summary.includes("godot") && !renderToStaticMarkup(render()).includes("godot"), "the old result is gone");
  } finally {
    h.runEffects = false; h.effects = []; h.effectDeps = []; renderOptions = {};
  }
});

test("Force and the last result do not pass to another game", async () => {
  reset("en");
  h.values = []; h.runEffects = true; h.effectDeps = [];
  const options = { defaultGamePath: "/game", initialTab: "apply" as const, allowPack: true };
  const checked = () => nodes(render()).filter(node => node.type === "input" && node.props.type === "checkbox" && node.props.checked);
  try {
    renderOptions = options;
    await flushEffects();
    await verifyAndInterrupt();
    const before = checked().length;
    for (const box of nodes(render()).filter(node => node.type === "input" && node.props.type === "checkbox" && !node.props.checked)) {
      box.props.onChange({ target: { checked: true } });
    }
    assert.ok(checked().length > before);
    renderOptions = { ...options, defaultGamePath: "/other" };
    await flushEffects();
    assert.equal(checked().length, before);
    assert.ok(!renderToStaticMarkup(render()).includes("verification retained"));
  } finally {
    h.runEffects = false; h.effects = []; h.effectDeps = []; renderOptions = {};
  }
});

test("a patch job that is still running reports its end after the dialog is gone", async () => {
  reset("en");
  h.values = []; h.runEffects = true; h.effectDeps = []; h.cleanups = []; h.unsubscribed = 0;
  renderOptions = { defaultGamePath: "/game", initialTab: "apply" as const };
  try {
    await flushEffects();
    await verifyAndInterrupt();
    await button(t("patch.applyBtn")).props.onClick();
    h.cleanups.splice(0).forEach(cleanup => cleanup());
    assert.equal(h.unsubscribed, 0, "leaving the page must not drop the job");
    h.toasts = [];
    h.jobHandlers!.onDone({ report: {
      patch_id: "late", patch_version: "1", replaced: 2, added: 1,
      baseline: "Pristine", dry_run: false, forced: false, user_edits_overwritten: [], messages: [],
    } });
    await new Promise(resolve => setTimeout(resolve, 20));
    assert.equal(h.toasts.length, 1);
    assert.equal(h.unsubscribed, 1);
  } finally {
    h.runEffects = false; h.effects = []; h.effectDeps = []; renderOptions = {};
  }
});

test("Pack does not detect a DLsite code that the user removed", async () => {
  reset("en");
  try {
    h.values = []; h.runEffects = true; h.effectDeps = [];
    renderOptions = { defaultGamePath: "/game", initialTab: "pack", allowPack: true };
    await flushEffects();
    const field = (placeholder: string) => nodes(render()).find(node => node.type === "input" && node.props.placeholder === placeholder);
    field(t("patch.outputPlaceholder")).props.onChange({ target: { value: "/patch.zip" } });
    const pack = async () => {
      await button(t("patch.packBtn"), 1).props.onClick();
      return [...calls].reverse().find(call => call.url.endsWith("/patch/pack"))!.body;
    };
    assert.equal((await pack()).detect_id, true);
    const code = nodes(nodes(render()).find(node => node.type === "label" && text(node).startsWith(t("patch.publish.rjCode")))).find(node => node.type === "input");
    code.props.onChange({ target: { value: "" } });
    const { detect_id, rj_code } = await pack();
    assert.deepEqual([detect_id, rj_code], [false, undefined]);
  } finally {
    h.runEffects = false; h.effects = []; h.effectDeps = []; renderOptions = {};
  }
});

test("a refused patch names the box that allows it", () => {
  for (const [raw, key] of [
    ["legacy patch requires explicit confirmation: zip has no locust-patch.json — pass --confirm-legacy to apply", "patch.verify.unconfirmedLegacy"],
    ["legacy patch requires explicit confirmation: structural-tier patch (no original hashes) requires --confirm-legacy or --force", "patch.verify.unconfirmed"],
    ["patch verification failed: dry-run cannot preview a patch transition that requires rollback; no files changed. Run verify to inspect the incoming version, or apply without dry-run when ready to replace the installed patch.", "api.error.patchDryRunReplaces"],
  ] as const) {
    for (const locale of ["en", "es"] as const) {
      setLocale(locale);
      assert.equal(localizeApiError(raw), t(key));
    }
  }
  setLocale("en");
});

test("Pack includes the original hashes by default only when their backup is recorded", async () => {
  const box = () => nodes(render()).filter(node => node.type === "label" && text(node).startsWith(t("patch.pristine")))
    .flatMap(nodes).find(node => node.type === "input" && node.props.type === "checkbox");
  const pack = async () => {
    const output = nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.outputPlaceholder"));
    output.props.onChange({ target: { value: "/patch.zip" } });
    await button(t("patch.packBtn"), 1).props.onClick();
    await new Promise(resolve => setTimeout(resolve, 0));
    return [...calls].reverse().find(call => call.url.endsWith("/patch/pack"))!.body;
  };
  try {
    for (const recorded of [true, false]) {
      reset("en");
      recordingsEmpty = !recorded;
      h.values = []; h.runEffects = true; h.effectDeps = [];
      renderOptions = { defaultGamePath: "/game", initialTab: "pack", allowPack: true };
      await flushEffects();
      assert.equal(box().props.checked, recorded);
      if (!recorded) continue;
      assert.equal((await pack()).pristine, true);
      box().props.onChange({ target: { checked: false } });
      await flushEffects();
      assert.equal(box().props.checked, false, "the user's choice stays");
      assert.equal((await pack()).pristine, false);
    }
  } finally {
    h.runEffects = false; h.effects = []; h.effectDeps = []; renderOptions = {}; recordingsEmpty = false;
  }
});

for (const root of ["/copies/game.pck-es", "/shared"]) test(`Godot pack uses recorded ${root} root; apply requires an explicit directory and preserves cancellation`, async () => {
  recordedRoot = root;
  reset("en");
  h.values = []; h.runEffects = true; h.effectDeps = [];
  renderOptions = { defaultGamePath: "/shared/game.pck", defaultGamePathIsFile: true, initialTab: "pack", initialBackupId: "original", allowPack: true };
  try {
    await flushEffects();
    assert.ok(nodes(render()).some(node => node.type === "input" && node.props.value === root));
    const pristine = nodes(render()).find(node => node.type === "input" && node.props.type === "checkbox" && node.props.checked === true);
    assert.ok(pristine, "incoming backup enables pristine hashes");
    const output = nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.outputPlaceholder"));
    output.props.onChange({ target: { value: "/patch.zip" } });
    await button(t("patch.packBtn"), 1).props.onClick();
    await new Promise(resolve => setTimeout(resolve, 0));
    assert.ok(calls.some(call => call.url.endsWith("/patch/pack")), JSON.stringify(h.toasts));
    let request = [...calls].reverse().find(call => call.url.endsWith("/patch/pack"))!.body;
    assert.equal(request.game_path, root);
    assert.equal(request.pristine, true);
    const pristineFolder = nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.pristinePathPlaceholder"));
    pristineFolder.props.onChange({ target: { value: "/clean" } });
    pristine.props.onChange({ target: { checked: false } });
    await button(t("patch.packBtn"), 1).props.onClick();
    await new Promise(resolve => setTimeout(resolve, 0));
    request = [...calls].reverse().find(call => call.url.endsWith("/patch/pack"))!.body;
    assert.equal(request.pristine, false);
    assert.ok(!("pristine_path" in request) && !("pristine_backup_id" in request));
    pristine.props.onChange({ target: { checked: true } });
    await button(t("patch.packBtn"), 1).props.onClick();
    await new Promise(resolve => setTimeout(resolve, 0));
    request = [...calls].reverse().find(call => call.url.endsWith("/patch/pack"))!.body;
    assert.equal(request.pristine_path, "/clean");
    assert.ok(!("pristine_backup_id" in request));
    await button(t("patch.apply")).props.onClick();
    const input = () => nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.placeholder.game"));
    assert.equal(input().props.value, "");
    assert.equal(button(t("patch.verify")).props.disabled, true);
    const browse = () => nodes(render()).find(node => node.type === "button" && node.props.title === t("common.browse"));
    h.selectedDirectory = null;
    await browse().props.onClick();
    assert.equal(input().props.value, "");
    h.selectedDirectory = "/explicit-target";
    await browse().props.onClick();
    assert.equal(input().props.value, "/explicit-target");
    assert.ok(h.pickerCalls.every(options => options.directory === true));
    await button(t("patch.pack")).props.onClick();
    assert.ok(nodes(render()).some(node => node.type === "input" && node.props.value === root));
  } finally {
    h.runEffects = false; h.effects = []; renderOptions = {};
  }
});

for (const locale of ["en", "es"] as const) {
  for (const initialTab of ["apply", "pack"] as const) {
    test(`${locale} opening ${initialTab} for a never-patched game loads empty recordings without status, recovery or errors`, async () => {
      reset(locale);
      recordingsEmpty = true; status = "not_patched";
      h.values = []; h.runEffects = true; h.effectDeps = []; h.effects = [];
      renderOptions = { allowPack: true, initialTab };
      try {
        await flushEffects();
        assert.equal(calls.filter(call => call.url.endsWith("/patch/recordings")).length, 1);
        assert.ok(calls.every(call => call.url.endsWith("/patch/recordings") || call.url.includes("/patch/identity?")), JSON.stringify(calls));
        if (initialTab === "pack") {
          assert.ok(calls.some(call => new URL(call.url).searchParams.get("game_path") === "/game"));
          assert.ok(text(nodes(render())).includes(t("patch.recordedLangsEmpty")));
          assert.equal(button(t("patch.packBtn"), 1).props.disabled, true);
        }
        await button(t("patch.apply")).props.onClick();
        await flushEffects();
        await button(t("patch.refreshStatus")).props.onClick();
        assert.deepEqual(calls.filter(call => call.url.endsWith("/patch/status")).map(call => call.body), [{ game_path: "/game" }]);
        assert.ok(text(nodes(render())).includes(t("patch.status", { status: t("patch.status.notPatched") })));
        assertRecovery(false);
        assert.deepEqual(h.logs, []);
        assert.deepEqual(h.apiLogs, []);
        assert.deepEqual(h.toasts, []);
      } finally {
        h.runEffects = false; h.effects = []; renderOptions = {};
      }
    });
  }
  test(`${locale} a real status conflict remains visible and logged instead of becoming an empty state`, async () => {
    reset(locale); statusConflict = true;
    await button(t("patch.refreshStatus")).props.onClick();
    assert.ok(text(nodes(render())).includes("invalid backup manifest"));
    assert.equal(h.apiLogs.length, 1);
    assert.equal(h.apiLogs[0][0], "error");
    assert.ok(String(h.apiLogs[0][1]).includes("409"));
    assertRecovery(false);
  });
}

test("the text fields of the patch dialog have names", () => {
  reset("en");
  try {
    for (const initialTab of ["apply", "pack"] as const) {
      h.values = [];
      renderOptions = { initialTab, allowPack: true };
      const tree = nodes(render());
      const labels = tree.filter(node => node.type === "label").map(node => node.props.htmlFor);
      const wrapped = new Set(tree.filter(node => node.type === "label").flatMap(nodes));
      for (const input of tree.filter(node => node.type === "input" && node.props.type !== "checkbox")) {
        const name = wrapped.has(input) || input.props["aria-label"] || labels.includes(input.props.id ?? "none");
        assert.ok(name, `${initialTab}: ${input.props.placeholder}`);
      }
    }
  } finally { renderOptions = {}; }
});

test("the dialog closes itself on Escape wherever it is opened, including Home", () => {
  reset("en");
  let closed = 0;
  renderOptions = { onClose() { closed++; } };
  try {
    render();
    assert.equal(h.a11yOptions?.open, true);
    assert.equal(h.a11yOptions?.ownEscape, true, "Home has no Escape hotkey of its own");
    h.a11yOptions?.onClose?.();
    assert.equal(closed, 1);
  } finally { renderOptions = {}; }
});

test("Editor leaves Escape to the open Patch dialog so one key press closes it once", () => {
  const source = readFileSync(new URL("../pages/Editor.tsx", import.meta.url), "utf8");
  const closePanel = source.match(/useHotkey\(\s*"closePanel",([\s\S]*?)\n\t\);/);
  assert.ok(closePanel, "Editor registers its Escape hotkey");
  assert.doesNotMatch(closePanel[1], /setShowPatchModal\(false\)/, "the hotkey must not close the Patch dialog as well");
  assert.match(closePanel[1], /!showPatchModal/, "the hotkey pauses while the Patch dialog owns Escape");
});

for (const locale of ["en", "es"] as const) test(`${locale} rollback without backend messages logs a localized count detail`, async () => {
  reset(locale);
  report.aborted_edited = []; report.messages = [];
  button(t("patch.rollback")).props.onClick();
  await rollbackConfirm().props.onConfirm();
  const log = h.logs.find(entry => entry[1] === t("activity.patch.rollback"));
  assert.ok(log, "rollback is logged");
  assert.equal(log[2], locale === "en" ? "restored 2, deleted 1" : "restaurados 2, eliminados 1");
});

test("rollback backend messages remain the raw activity detail", async () => {
  reset("es");
  report.aborted_edited = [];
  button(t("patch.rollback")).props.onClick();
  await rollbackConfirm().props.onConfirm();
  assert.equal(h.logs.find(entry => entry[1] === t("activity.patch.rollback"))?.[2], "preview <message>");
});

for (const locale of ["en", "es"] as const) test(`${locale} a completed apply logs a localized count detail`, async () => {
  reset(locale);
  await verifyAndInterrupt();
  await button(t("patch.applyBtn")).props.onClick();
  h.jobHandlers!.onDone({ report: {
    patch_id: "apply-result", patch_version: "1", replaced: 2, added: 1,
    baseline: "Pristine", dry_run: false, forced: false, user_edits_overwritten: [], messages: [],
  } });
  await settleApply();
  const log = h.logs.find(entry => entry[1] === t("activity.patch.applied", { id: "apply-result", version: "1" }));
  assert.ok(log, "apply is logged");
  assert.equal(log[2], locale === "en" ? "replaced 2, added 1, baseline Original game" : "reemplazados 2, añadidos 1, base Juego original");
});

for (const locale of ["en", "es"] as const) test(`${locale} a completed pack logs a localized size detail`, async () => {
  recordedRoot = "/game";
  reset(locale);
  h.values = []; h.runEffects = true; h.effectDeps = []; h.effects = [];
  renderOptions = { initialTab: "pack", allowPack: true };
  try {
    await flushEffects();
    nodes(render()).find(node => node.type === "input" && node.props.placeholder === t("patch.outputPlaceholder"))
      .props.onChange({ target: { value: "/patch.zip" } });
    await button(t("patch.packBtn"), 1).props.onClick();
    await new Promise(resolve => setTimeout(resolve, 0));
    const log = h.logs.find(entry => entry[1] === t("activity.patch.packed", { id: "godot", version: "1" }));
    assert.ok(log, JSON.stringify(h.logs));
    assert.equal(log[2], locale === "en" ? "1 file(s), 200 bytes, tier strict" : "1 archivo(s), 200 bytes, nivel estricto");
  } finally {
    h.runEffects = false; h.effects = []; renderOptions = {}; recordedRoot = "/copies/game.pck-es";
  }
});

test("every control PatchModal renders itself uses the accent focus ring", () => {
  const url = new URL("./PatchModal.tsx", import.meta.url);
  const source = ts.createSourceFile(url.pathname, readFileSync(url, "utf8"), ts.ScriptTarget.Latest, true, ts.ScriptKind.TSX);
  const missing: string[] = [];
  let checked = 0;
  const visit = (node: ts.Node): void => {
    if ((ts.isJsxOpeningElement(node) || ts.isJsxSelfClosingElement(node)) && ["button", "input", "select", "textarea", "summary"].includes(node.tagName.getText(source))) {
      checked++;
      const className = node.attributes.properties.find(attribute => ts.isJsxAttribute(attribute) && attribute.name.getText(source) === "className");
      if (!className || !/focus(-visible)?:ring-accent-fg/.test(className.getText(source))) {
        missing.push(`${node.tagName.getText(source)}:${source.getLineAndCharacterOfPosition(node.getStart(source)).line + 1}`);
      }
    }
    ts.forEachChild(node, visit);
  };
  visit(source);
  assert.ok(checked >= 5, `scan found ${checked} controls`);
  assert.deepEqual(missing, []);
});
