import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { after, beforeEach, test } from "node:test";
import { renderToStaticMarkup } from "react-dom/server";
import { ApiError, PROJECT_BUSY_EN } from "../lib/apiError";
import { setLocale, t } from "../lib/i18n";
import { draftEntryKey, draftProjectKey, editDraft, saveDraft, useDraftStore } from "../stores/draftStore";
import { useEditorStore } from "../stores/editorStore";
import { useLogStore } from "../stores/logStore";
import { useProjectStore } from "../stores/projectStore";
import { useQueueStore } from "../stores/queueStore";

const h = {
	stores: { useDraftStore, useEditorStore, useProjectStore, useQueueStore } as Record<string, any>,
	t,
	effect: () => {},
	writes: [] as unknown[],
	write: async (_id: string): Promise<void> => {},
	async patchString(id: string, patch: { translation: string }) {
		h.writes.push([id, patch]);
		await h.write(id);
		return { id, translation: patch.translation || null };
	},
};
(globalThis as any).__unsaved = h;
// Call the component without a renderer: hooks read the real stores.
const hooks = registerHooks({
	resolve(specifier, context, nextResolve) {
		const parent = context.parentURL ?? "";
		let source: string | undefined;
		if (parent.endsWith("/components/UnsavedEditsBar.tsx")) {
			const store = specifier.match(/^\.\.\/stores\/(draft|editor|project|queue)Store$/)?.[1];
			if (store) {
				const name = `use${store[0].toUpperCase()}${store.slice(1)}Store`;
				source = `const store=globalThis.__unsaved.stores.${name};export const ${name}=Object.assign(select=>select(store.getState()),{getState:store.getState});`;
			}
			if (specifier === "react") source = "export const useEffect=effect=>{globalThis.__unsaved.effect=effect;};";
			if (specifier === "../lib/i18n") source = "export const useT=()=>globalThis.__unsaved.t;";
		}
		if (parent.endsWith("/lib/unsavedEdits.ts") && specifier === "./api") {
			source = "export const patchString=(id,patch)=>globalThis.__unsaved.patchString(id,patch);";
		}
		if (source) return { shortCircuit: true, url: `data:text/javascript,${encodeURIComponent(source)}` };
		return nextResolve(specifier, context);
	},
});
const { default: UnsavedEditsBar } = await import("./UnsavedEditsBar");
const { refusedEdits } = await import("../lib/unsavedEdits");
const project = { path: "C:/game", name: "Game", format_id: "html-game" };
const projectKey = draftProjectKey(project);
const draftKey = (id: string) => draftEntryKey(projectKey, id);
const left = () => refusedEdits(useDraftStore.getState().drafts, projectKey);
const html = () => {
	const bar = UnsavedEditsBar({ projectKey });
	return bar ? renderToStaticMarkup(bar) : "";
};
const settle = async () => { for (let i = 0; i < 20; i++) await new Promise(resolve => setImmediate(resolve)); };
async function refuse(id: string, text: string, error: Error) {
	editDraft(draftKey(id), text, null);
	await saveDraft(draftKey(id), "", async () => { throw error; });
}
beforeEach(() => {
	setLocale("en");
	h.writes = []; h.write = async () => {};
	useDraftStore.setState({ drafts: {}, records: [], persistenceIssue: null, persistenceIssues: {} });
	useEditorStore.setState({ isTranslating: true, validationWorklist: null });
	useProjectStore.setState({ project, confirmedOpenProjectKey: projectKey, projectTransitionInProgress: false });
});
after(() => { hooks.deregister(); setLocale("en"); Reflect.deleteProperty(globalThis, "__unsaved"); });

test("edits that a translation refused are saved in order when it ends", async () => {
	assert.equal(html(), "");
	await refuse("a", "One", new Error("busy"));
	await refuse("b", "Two", new Error("busy"));
	editDraft(draftKey("typing"), "Not finished", null);
	editDraft(draftEntryKey("another project", "a"), "Other", null);
	assert.deepEqual(left(), ["a", "b"]);
	assert.match(html(), /Edits waiting to be saved: 2\./);
	assert.doesNotMatch(html(), /<button/);
	h.effect();
	await settle();
	assert.deepEqual(h.writes, [], "the translation still runs");
	useEditorStore.setState({ isTranslating: false });
	html();
	h.effect();
	h.effect();
	await settle();
	assert.deepEqual(h.writes, [
		["a", { translation: "One", expected_translation: null }],
		["b", { translation: "Two", expected_translation: null }],
	]);
	assert.equal(html(), "");
	assert.equal(useDraftStore.getState().drafts[draftKey("typing")].text, "Not finished");
});

test("an edit that is still refused stays visible and can be opened", async () => {
	await refuse("a", "One", new Error("busy"));
	await refuse("b", "Two", new Error("busy"));
	await refuse("c", "Three", new ApiError("409: translation changed since it was loaded"));
	useEditorStore.setState({ isTranslating: false });
	h.write = async id => { if (id === "a") throw new ApiError("500: offline"); };
	html();
	h.effect();
	await settle();
	assert.deepEqual(h.writes.map((write: any) => write[0]), ["a", "b"], "a conflict is for the person");
	assert.deepEqual(left(), ["a", "c"]);
	assert.match(html(), /Edits not saved: 2\./);
	assert.match(html(), /Save now/);
	const bar: any = UnsavedEditsBar({ projectKey });
	const buttons = bar.props.children[1].props.children;
	buttons[1].props.onClick();
	assert.deepEqual(useEditorStore.getState().validationWorklist, ["a", "c"]);
	h.write = async () => {};
	buttons[0].props.onClick();
	await settle();
	assert.deepEqual(left(), ["c"]);
	assert.doesNotMatch(html(), /Save now/, "a conflict cannot be saved again as it is");
	setLocale("es");
	assert.match(html(), /Cambios sin guardar: 1\./);
});

test("an edit in progress, an older session and a lost row are not saved by themselves", async () => {
	for (const id of ["first", "typing", "old", "gone"]) await refuse(id, id, new Error("busy"));
	useDraftStore.setState(({ drafts }) => ({ drafts: { ...drafts,
		[draftKey("old")]: { ...drafts[draftKey("old")], restored: true },
	} }));
	useEditorStore.setState({ isTranslating: false });
	h.write = async id => {
		if (id === "first") editDraft(draftKey("typing"), "typing ag", null);
		if (id === "gone") throw new ApiError("404: entry not found");
	};
	assert.match(html(), /Edits not saved: 4\./);
	h.effect();
	await settle();
	assert.deepEqual(h.writes.map((write: any) => write[0]), ["first", "gone"]);
	assert.equal(useDraftStore.getState().drafts[draftKey("typing")].text, "typing ag");
	assert.deepEqual(left().sort(), ["gone", "old"], "nothing is thrown away");
	assert.match(html(), /Some are from before the project was last opened.*no longer has the text of 1 of them/s);
	const buttons = (UnsavedEditsBar({ projectKey }) as any).props.children[1].props.children;
	buttons[0].props.onClick();
	await settle();
	assert.deepEqual(left(), ["gone"], "the person can save the older one");
	buttons[2].props.onClick();
	assert.deepEqual(left(), []);
	assert.equal(useLogStore.getState().entries.some(entry => entry.detail === "gone"), true, "the log has the text");
});

test("a project that is still busy is asked again", async () => {
	await refuse("a", "One", new Error("busy"));
	useEditorStore.setState({ isTranslating: false });
	let refusals = 2;
	h.write = async () => { if (refusals-- > 0) throw new ApiError(`409: ${PROJECT_BUSY_EN}`); };
	html();
	h.effect();
	for (let i = 0; i < 100 && left().length + refusals >= 0 && h.writes.length < 3; i++) {
		await new Promise(resolve => setTimeout(resolve, 50));
	}
	await settle();
	assert.equal(h.writes.length, 3);
	assert.deepEqual(left(), []);
});

test("a save that finds a new translation stops and leaves the rest for its end", async () => {
	await refuse("a", "One", new Error("busy"));
	await refuse("b", "Two", new Error("busy"));
	useEditorStore.setState({ isTranslating: false });
	h.write = async () => {
		useEditorStore.setState({ isTranslating: true });
		throw new ApiError(`409: ${PROJECT_BUSY_EN}`);
	};
	html();
	h.effect();
	await settle();
	assert.equal(h.writes.length, 1);
	assert.deepEqual(left().sort(), ["a", "b"]);
});

test("nothing is written to a project that is not the open one", async () => {
	await refuse("a", "One", new Error("busy"));
	useEditorStore.setState({ isTranslating: false });
	useProjectStore.setState({ confirmedOpenProjectKey: null });
	html();
	h.effect();
	await settle();
	assert.deepEqual(h.writes, []);
	assert.deepEqual(left(), ["a"]);
});

test("a refused status is not an edit, and is not written as a text", async () => {
	editDraft(draftKey("a"), "Same", "Same");
	await saveDraft(draftKey("a"), "Same", async () => { throw new Error("busy"); }, false, true);
	assert.deepEqual(left(), []);
});
