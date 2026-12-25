import assert from "node:assert/strict";
import { test } from "node:test";
import { registerHooks } from "node:module";
import { ApiError } from "../lib/apiError";
import { setLocale, t } from "../lib/i18n";
import * as drafts from "../stores/draftStore";
import { useProjectStore } from "../stores/projectStore";
import { useEditorStore } from "../stores/editorStore";
import type { StringEntry } from "../lib/api";

const project = { path: "C:/fixture", name: "Fixture", format_id: "html-game" };
const projectKey = drafts.draftProjectKey(project);
const key = drafts.draftEntryKey(projectKey, "row");
const conflict = "translation changed since it was loaded";
const h = {
  t, drafts, useProjectStore, useEditorStore,
  states: [] as any[], cursor: 0, columns: [] as any[],
  status: "translated", afterTranslationSave: null as (() => void) | null,
  server: "V0" as string | null, calls: [] as any[], failRead: false,
  async patchString(_id: string, data: any) {
    h.calls.push(data);
    if ("expected_translation" in data && data.expected_translation !== h.server) throw new ApiError(`409: ${conflict}`);
    if ("translation" in data) {
      const cleared = data.translation === "" && !("status" in data);
      h.server = cleared ? null : data.translation;
      h.status = cleared ? "pending" : "translated";
    }
    if ("status" in data) h.status = data.status;
    const saved = { ...entry, translation: h.server, status: h.status };
    if ("translation" in data) h.afterTranslationSave?.();
    return saved;
  },
  async getString() {
    if (h.failRead) throw new Error("offline");
    return { translation: h.server };
  },
};
(globalThis as any).__staleSave = h;
registerHooks({
  resolve(specifier, context, nextResolve) {
    if (/\/components\/(DetailPanel|StringTable)\.tsx$/.test(context.parentURL ?? "")) {
      const preamble = "const h=globalThis.__staleSave;";
      const stubs: Record<string, string> = {
        react: `export const useState=initial=>{const i=h.cursor++;if(!(i in h.states))h.states[i]=initial;return [h.states[i],value=>{h.states[i]=value;}];};export const useRef=initial=>{const i=h.cursor++;return h.states[i]??=( {current:initial});};export const useEffect=()=>{};export const useMemo=fn=>fn();`,
        "../lib/i18n": "export const useT=()=>h.t;",
        "../lib/modalA11y": "export const isTopmostOverlayDialog=()=>false;export const useModalA11y=()=>({dialogRef:{current:null},dialogProps:{}});",
        "../lib/api": "export const patchString=h.patchString;export const getString=h.getString;export const getConfig=async()=>({});export const encodedByteLen=()=>0;",
        "../stores/draftStore": `export const useDraftStore=Object.assign(selector=>selector(h.drafts.useDraftStore.getState()),{getState:h.drafts.useDraftStore.getState});${Object.keys(drafts).filter(k => k !== "useDraftStore").map(k => `export const ${k}=h.drafts.${k};`).join("")}`,
        "../stores/projectStore": "export const useProjectStore=Object.assign(selector=>selector(h.useProjectStore.getState()),{getState:h.useProjectStore.getState});",
        "../stores/editorStore": "export const useEditorStore=selector=>selector?selector(h.useEditorStore.getState()):h.useEditorStore.getState();",
        "@tanstack/react-query": "export const useQuery=()=>({data:undefined});export const useQueryClient=()=>({invalidateQueries:async()=>{}});",
        "@tanstack/react-table": "export const useReactTable=options=>{h.columns=options.columns;return {getHeaderGroups:()=>[],getRowModel:()=>({rows:[]})};};export const getCoreRowModel=()=>{};export const getSortedRowModel=()=>{};export const flexRender=()=>null;",
      };
      if (stubs[specifier]) return { shortCircuit: true, url: `data:text/javascript,${encodeURIComponent(preamble + stubs[specifier])}` };
    }
    return nextResolve(specifier, context);
  },
});
const { default: DetailPanel } = await import("./DetailPanel");
const { default: StringTable } = await import("./StringTable");
function nodes(node: any): any[] {
  if (!node || typeof node !== "object") return [];
  if (Array.isArray(node)) return node.flatMap(nodes);
  return [node, ...nodes(node.props?.children)];
}
const entry: StringEntry = { id: "row", source: "Source", translation: "V0", status: "translated", tags: [], metadata: {}, created_at: "2026-01-01", file_path: "story.html", context: null, provider_used: null, char_limit: null, translated_at: null, reviewed_at: null };
function render(kind: string, row = entry) {
  h.cursor = 0;
  if (kind === "detail") return DetailPanel({ projectKey, entry: row, onRefetch() {}, onClose() {} });
  const inlineStates = h.states;
  h.states = [];
  StringTable({ data: [row], onRefetch() {} });
  h.states = inlineStates;
  const cell = h.columns.find(c => c.accessorKey === "translation").cell({ row: { original: row } });
  h.cursor = 0;
  return cell.type(cell.props);
}
function reset() {
  h.states = []; h.calls = []; h.server = "V0"; h.failRead = false; h.status = "translated"; h.afterTranslationSave = null;
  drafts.useDraftStore.setState({ drafts: {}, records: [], persistenceIssue: null, persistenceIssues: {} });
  useProjectStore.setState({ project });
  setLocale("en");
}

test("memory Use edits the existing draft without saving and ignores stale project callbacks", () => {
  reset();
  const suggestionBlock = nodes(render("detail")).find(n => n.props.onUse && n.props.entry?.id === entry.id);
  assert.ok(suggestionBlock);
  suggestionBlock.props.onUse("Suggested translation");
  assert.equal(drafts.useDraftStore.getState().drafts[key].text, "Suggested translation");
  assert.equal(drafts.useDraftStore.getState().drafts[key].baseline, "V0");
  assert.equal(h.calls.length, 0);
  assert.equal(h.server, "V0");
  useProjectStore.setState({ project: { ...project, path: "C:/other" } });
  suggestionBlock.props.onUse("Stale suggestion");
  assert.equal(drafts.useDraftStore.getState().drafts[key].text, "Suggested translation");
  assert.equal(h.calls.length, 0);
});

async function editAndSave(kind: string) {
  let tree = render(kind);
  if (kind === "inline") {
    nodes(tree).find(n => n.type === "button" && n.props["aria-label"]?.startsWith(t("table.editTranslation"))).props.onClick({ stopPropagation() {} });
    tree = render(kind);
  }
  const textarea = nodes(tree).find(n => n.type === "textarea");
  textarea.props.onFocus?.();
  textarea.props.onChange({ target: { value: "A draft" } });
  h.server = "V1";
  // A refetch while editing must never rebase A's draft onto B's value.
  tree = render(kind, { ...entry, translation: "V1" });
  await nodes(tree).find(n => n.type === "textarea").props.onBlur();
}
for (const kind of ["detail", "inline"]) {
  test(`${kind}: conflict preserves text and offers localized recovery actions`, async () => {
    reset();
    await editAndSave(kind);
    assert.equal(h.server, "V1");
    assert.equal(h.calls[0].expected_translation, "V0");
    assert.equal(drafts.useDraftStore.getState().drafts[key].text, "A draft");
    for (const locale of ["en", "es"] as const) {
      setLocale(locale);
      const tree = nodes(render(kind));
      assert.ok(tree.some(n => n.props.role === "alert" && n.props.children === t("api.error.translationConflict")));
      assert.ok(tree.some(n => n.type === "button" && n.props.children === t("detail.loadLatest")));
      assert.ok(tree.some(n => n.type === "button" && n.props.children === t("detail.overwrite")));
    }
  });
  test(`${kind}: Load latest fetches the current value and rebases the draft`, async () => {
    reset();
    await editAndSave(kind);
    h.server = "V2";
    const button = nodes(render(kind)).find(n => n.type === "button" && n.props.children === t("detail.loadLatest"));
    assert.ok(button, "Load latest is explicit");
    await button.props.onClick();
    assert.equal(drafts.useDraftStore.getState().drafts[key].text, "V2");
    assert.equal(drafts.useDraftStore.getState().drafts[key].baseline, "V2");
    assert.equal(h.calls.length, 1, "loading must not write");
  });
  test(`${kind}: Overwrite resends the retained text without the guard`, async () => {
    reset();
    await editAndSave(kind);
    const button = nodes(render(kind)).find(n => n.type === "button" && n.props.children === t("detail.overwrite"));
    assert.ok(button, "Overwrite is explicit");
    await button.props.onClick();
    assert.equal(h.server, "A draft");
    assert.equal(h.calls.length, 2);
    assert.equal(h.calls[1].expected_translation, undefined);
    assert.equal(drafts.useDraftStore.getState().drafts[key].error, null);
  });
  test(`${kind}: a failed Load latest shows the failure and keeps both recovery actions`, async () => {
    reset();
    await editAndSave(kind);
    h.failRead = true;
    const button = nodes(render(kind)).find(n => n.type === "button" && n.props.children === t("detail.loadLatest"));
    await button.props.onClick();
    const tree = nodes(render(kind));
    assert.equal(drafts.useDraftStore.getState().drafts[key].text, "A draft");
    assert.ok(tree.some(n => n.props.role === "alert" && n.props.children === "offline"));
    assert.ok(tree.some(n => n.type === "button" && n.props.children === t("detail.overwrite")));
  });
}

test("inline: cancelling a further edit does not disable explicit Overwrite", async () => {
  reset();
  await editAndSave("inline");
  nodes(render("inline")).find(n => n.type === "button" && n.props["aria-label"]?.startsWith(t("table.editTranslation"))).props.onClick({ stopPropagation() {} });
  const textarea = nodes(render("inline")).find(n => n.type === "textarea");
  textarea.props.onChange({ target: { value: "Further edit to cancel" } });
  let focused = 0, prevented = false, stopped = false;
  let blur: Promise<void> | undefined;
  const row = { focus() { focused++; blur = textarea.props.onBlur(); } };
  textarea.props.onKeyDown({
    key: "Escape",
    currentTarget: { closest(selector: string) { assert.equal(selector, "tr"); return row; } },
    preventDefault() { prevented = true; },
    stopPropagation() { stopped = true; },
  });
  await blur;
  assert.equal(focused, 1, "Escape returns focus to the containing row");
  assert.equal(prevented, true);
  assert.equal(stopped, true, "inline cancellation does not close the detail panel");
  assert.equal(nodes(render("inline")).some(n => n.type === "textarea"), false);
  assert.equal(drafts.useDraftStore.getState().drafts[key].text, "A draft", "cancel restores the retained conflicted draft");
  assert.equal(drafts.useDraftStore.getState().drafts[key].conflict, true);
  assert.equal(h.server, "V1");
  assert.equal(h.calls.length, 1, "focus-transfer blur does not save cancelled text");
  await nodes(render("inline")).find(n => n.type === "button" && n.props.children === t("detail.overwrite")).props.onClick();
  assert.equal(h.server, "A draft");
  assert.equal(h.calls.length, 2);
  assert.deepEqual(h.calls[1], { translation: "A draft" }, "explicit Overwrite still omits the guard after cancellation");
  assert.equal(drafts.useDraftStore.getState().drafts[key].conflict, false);
});

for (const translation of ["V0", null, ""] as const) {
  test(`history restore guards against the current translation (${JSON.stringify(translation)})`, async () => {
    reset(); h.server = translation;
    // An existing draft must not supply an obsolete baseline to restore.
    drafts.editDraft(key, "Unsaved", "obsolete");
    const tree = render("detail", { ...entry, translation });
    const history = nodes(tree).find(n => typeof n.type === "function" && n.type.name === "StringHistory");
    assert.ok(history);
    await history.props.onRestore("Historic version");
    assert.deepEqual(h.calls, [{ translation: "Historic version", expected_translation: translation }]);
    assert.equal(h.server, "Historic version");
  });
}

test("history restore preserves the selected version on conflict and reuses explicit Overwrite", async () => {
  reset();
  const history = nodes(render("detail")).find(n => typeof n.type === "function" && n.type.name === "StringHistory");
  h.server = "Changed elsewhere";
  await history.props.onRestore("Historic version");
  assert.equal(h.server, "Changed elsewhere");
  assert.equal(drafts.useDraftStore.getState().drafts[key].text, "Historic version");
  const overwrite = nodes(render("detail")).find(n => n.type === "button" && n.props.children === t("detail.overwrite"));
  assert.ok(overwrite);
  await overwrite.props.onClick();
  assert.equal(h.server, "Historic version");
  assert.equal(h.calls[1].expected_translation, undefined);
});

test("history can restore an empty translation over a null current translation", async () => {
  reset(); h.server = null;
  const history = nodes(render("detail", { ...entry, translation: null })).find(n => typeof n.type === "function" && n.type.name === "StringHistory");
  await history.props.onRestore("");
  assert.deepEqual(h.calls, [{ translation: "", expected_translation: null }]);
  assert.equal(h.server, null);
});

for (const status of ["approved", "pending"]) {
  test(`detail: a text cleared here and then marked ${status}`, async () => {
    reset();
    const button = (row = entry) => nodes(render("detail", row)).find(n => n.type === "button" && n.props.children?.props?.status === status);
    nodes(render("detail")).find(n => n.type === "textarea").props.onChange({ target: { value: "" } });
    await nodes(render("detail")).find(n => n.type === "textarea").props.onBlur();
    assert.deepEqual([h.server, h.status], [null, "pending"]);
    await button({ ...entry, translation: null, status: "pending" }).props.onClick();
    // Someone who approves the empty box wants a blank in the game.
    assert.deepEqual([h.server, h.status], [status === "approved" ? "" : null, status]);
    assert.equal(drafts.useDraftStore.getState().drafts[key], undefined);
  });
}

for (const baseline of ["V0", null, ""] as const) {
  test(`detail status-only update sends the saved nullable baseline (${JSON.stringify(baseline)})`, async () => {
    reset(); h.server = baseline;
    const tree = render("detail", { ...entry, translation: baseline });
    await nodes(tree).find(n => n.type === "button" && n.props.children?.props?.status === "approved").props.onClick();
    assert.deepEqual(h.calls, [{ status: "approved", expected_translation: baseline }]);
    assert.equal(h.status, "approved");
  });
}

test("detail status change uses the just-saved draft as its baseline", async () => {
  reset();
  nodes(render("detail")).find(n => n.type === "textarea").props.onChange({ target: { value: "V-review" } });
  await nodes(render("detail")).find(n => n.type === "button" && n.props.children?.props?.status === "approved").props.onClick();
  assert.deepEqual(h.calls, [
    { translation: "V-review", expected_translation: "V0" },
    { status: "approved", expected_translation: "V-review" },
  ]);
  assert.equal(h.server, "V-review");
  assert.equal(h.status, "approved");
});

for (const edited of [false, true]) {
  test(`detail ${edited ? "edited" : "unchanged"} status conflict preserves the draft and reuses stale-save recovery`, async () => {
    reset();
    if (edited) {
      nodes(render("detail")).find(n => n.type === "textarea").props.onChange({ target: { value: "V-review" } });
      // The competing client saves after our translation write, before our status write.
      h.afterTranslationSave = () => { h.server = "V2"; h.status = "reviewed"; };
    } else { h.server = "V2"; h.status = "reviewed"; }
    await nodes(render("detail")).find(n => n.type === "button" && n.props.children?.props?.status === "approved").props.onClick();
    assert.equal(h.server, "V2");
    assert.equal(h.status, "reviewed");
    assert.deepEqual(h.calls[h.calls.length - 1], { status: "approved", expected_translation: edited ? "V-review" : "V0" });
    const draft = drafts.useDraftStore.getState().drafts[key];
    assert.equal(draft.text, edited ? "V-review" : "V0");
    assert.equal(draft.conflict, true);
    for (const locale of ["en", "es"] as const) {
      setLocale(locale);
      const tree = nodes(render("detail"));
      assert.ok(tree.some(n => n.props.role === "alert" && n.props.children === t("api.error.translationConflict")));
      assert.ok(tree.some(n => n.type === "button" && n.props.children === t("detail.loadLatest")));
      assert.ok(tree.some(n => n.type === "button" && n.props.children === t("detail.overwrite")));
    }
    const writes = h.calls.length;
    await nodes(render("detail")).find(n => n.type === "button" && n.props.children?.props?.status === "approved").props.onClick();
    assert.equal(h.calls.length, writes, "status retry waits for explicit conflict recovery");
    await nodes(render("detail")).find(n => n.type === "button" && n.props.children === t("detail.loadLatest")).props.onClick();
    assert.equal(drafts.useDraftStore.getState().drafts[key].text, "V2");
  });
}
