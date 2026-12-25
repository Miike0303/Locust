import { patchString, type StringEntry } from "./api";
import { ApiError } from "./apiError";
import { t } from "./i18n";
import { en } from "./i18n/en";
import { es } from "./i18n/es";
import { isProjectScopedQueryEnabled } from "./projectScope";
import { invalidateProjectData, queryClient, showSavedRow } from "./queryClient";
import { acknowledgeDraft, draftEntryKey, saveDraft, useDraftStore, type EntryDraft } from "../stores/draftStore";
import { useEditorStore } from "../stores/editorStore";
import { addLog } from "../stores/logStore";
import { addToast } from "../stores/toastStore";

/**
 * "all": every edit that the project refused. "save": without the conflicts,
 * which only the person can decide. "auto": without those from before the
 * project was last opened too, because the original text may have changed.
 */
type Which = "all" | "save" | "auto";

// A draft keeps its message in the language of that moment. The first one is of older versions.
const ROW_GONE: readonly string[] = ["Entry not found", en["api.error.entryNotFound"], es["api.error.entryNotFound"]];

/** The project no longer has the row, so there is nothing to save it to. */
function isLost(draft: EntryDraft): boolean {
	return !draft.conflict && draft.error !== null && ROW_GONE.includes(draft.error);
}

function waits(draft: EntryDraft, which: Which): boolean {
	if (draft.conflict || isLost(draft)) return which === "all";
	if (!draft.error || draft.text === (draft.baseline ?? "")) return false;
	if (which !== "all" && draft.baseline === undefined) return false;
	return which !== "auto" || !draft.restored;
}

/** The rows of a project with an edit that was refused, not with one that is being typed. */
export function refusedEdits(drafts: Record<string, EntryDraft>, projectKey: string, which: Which = "all"): string[] {
	return Object.entries(drafts).flatMap(([key, draft]) => {
		if (!waits(draft, which)) return [];
		const [owner, id] = JSON.parse(key) as [string, string];
		return owner === projectKey ? [id] : [];
	});
}

/** The edits of rows that the project no longer has. */
export function lostEdits(drafts: Record<string, EntryDraft>, projectKey: string): string[] {
	return refusedEdits(drafts, projectKey).filter(id => isLost(drafts[draftEntryKey(projectKey, id)]));
}

/** Only when the person asks for it. The log keeps the texts of this session. */
export function discardLostEdits(projectKey: string): void {
	const { drafts } = useDraftStore.getState();
	for (const id of lostEdits(drafts, projectKey)) {
		const key = draftEntryKey(projectKey, id);
		addLog("info", t("unsaved.discarded"), drafts[key].text, "project");
		acknowledgeDraft(key, drafts[key].text);
	}
}

let last: Promise<void> = Promise.resolve();

/** Save those edits again, after an earlier call. The project refuses one whose row changed meanwhile. */
export function saveRefusedEdits(projectKey: string, which: "save" | "auto"): Promise<void> {
	last = last.then(() => saveAll(projectKey, which)).catch(() => {});
	return last;
}

async function saveAll(projectKey: string, which: "save" | "auto"): Promise<void> {
	let count = 0;
	// One after another: the project takes one write at a time.
	for (const id of refusedEdits(useDraftStore.getState().drafts, projectKey, which)) {
		const result = await saveOne(projectKey, id, which);
		if (result === "busy") break;
		if (result === "saved") count++;
	}
	if (count === 0) return;
	addToast("info", t("unsaved.saved", { count }));
	await invalidateProjectData(queryClient, projectKey);
}

const RETRIES = 10;

async function saveOne(projectKey: string, id: string, which: "save" | "auto"): Promise<"saved" | "left" | "busy"> {
	const key = draftEntryKey(projectKey, id);
	for (let attempt = 0; attempt <= RETRIES; attempt++) {
		// A translation that ends, or another save, holds the project a moment longer.
		if (attempt > 0) await new Promise(resolve => setTimeout(resolve, 300));
		const draft = useDraftStore.getState().drafts[key];
		// Somebody may be typing in this row again by now.
		if (!isProjectScopedQueryEnabled(projectKey) || !draft || !waits(draft, which)) return "left";
		let saved: StringEntry | undefined;
		let refusal: unknown;
		await saveDraft(key, draft.baseline ?? "", async (translation, expected) => {
			if (!isProjectScopedQueryEnabled(projectKey)) throw new Error(t("detail.projectChanged"));
			saved = await patchString(id, { translation, expected_translation: expected })
				.catch((error: unknown) => { refusal = error; throw error; });
		});
		if (saved) {
			showSavedRow(queryClient, projectKey, saved);
			acknowledgeDraft(key, saved.translation ?? "");
			return "saved";
		}
		// After a new translation the bar saves the rest.
		if (useEditorStore.getState().isTranslating) return "busy";
		if (!(refusal instanceof ApiError) || refusal.key !== "api.error.projectBusy") return "left";
	}
	return "busy";
}
