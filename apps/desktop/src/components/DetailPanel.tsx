import { useState, useEffect, useRef, type Ref } from "react";
import { AlertTriangle, ChevronDown, ChevronRight, X } from "lucide-react";
import clsx from "clsx";
import type { StringEntry, StringStatus } from "../lib/api";
import { encodedByteLen, getString, patchString } from "../lib/api";
import { binaryBudgetHint } from "../lib/binaryBudget";
import { refuseHeldEnter } from "../lib/hotkeyPolicy";
import { useT } from "../lib/i18n";
import { acknowledgeDraft, draftAlternatives, selectDraftAlternative, draftEntryKey, draftProjectKey, editDraft, loadLatestDraft, openDraft, restoreDraft, saveDraft, useDraftStore } from "../stores/draftStore";
import { useProjectStore } from "../stores/projectStore";
import StringHistory from "./StringHistory";
import MemorySuggestions from "./MemorySuggestions";
import TextFitPreview, { isTextFitEligible } from "./TextFitPreview";
import { isCompactLayout, subscribeCompactLayout } from "../lib/layoutPrefs";
import { isTopmostOverlayDialog, useModalA11y } from "../lib/modalA11y";

import { StatusBadge, statusStyles } from "../lib/statusStyles";

const statusButtons: readonly StringStatus[] = ["pending", "reviewed", "approved"];

interface DetailPanelProps {
	projectKey: string;
	entry: StringEntry;
	sampleSources?: readonly string[];
	onRefetch: (saved?: StringEntry, previous?: StringEntry) => void;
	onClose: () => void;
	panelRef?: Ref<HTMLElement>;
}

export default function DetailPanel({
	projectKey,
	entry,
	sampleSources,
	onRefetch,
	onClose,
	panelRef,
}: DetailPanelProps) {
	const t = useT();
	const [compact, setCompact] = useState(isCompactLayout);
	useEffect(() => subscribeCompactLayout(setCompact), []);
	const translationRef = useRef<HTMLTextAreaElement>(null);
	const closeButtonRef = useRef<HTMLButtonElement>(null);
	const fallbackFocusRef = useRef<HTMLElement | null>(null);
	const { dialogRef, dialogProps } = useModalA11y({
		open: compact,
		onClose,
		ownEscape: true,
		ariaLabel: t("detail.title"),
		initialFocusRef: translationRef,
	});
	const fieldId = `detail-${encodeURIComponent(entry.id)}`;
	const draftKey = draftEntryKey(projectKey, entry.id);
	const draft = useDraftStore((state) => state.drafts[draftKey]);
	const records = useDraftStore((state) => state.records);
	const persistenceIssue = useDraftStore((state) => state.persistenceIssues[draftKey] ?? state.persistenceIssue);
	const alternatives = draftAlternatives(draftKey, records, draft);
	const translation = draft?.text ?? entry.translation ?? "";
	const [showMeta, setShowMeta] = useState(false);
	const [actionError, setActionError] = useState<string | null>(null);
	const saving = draft?.saving ?? false;
	const [changingStatus, setChangingStatus] = useState(false);
	// A disabled preferred field cannot receive the shared modal's initial focus.
	const savedFromField = useRef(false);
	useEffect(() => {
		if (!compact) {
			fallbackFocusRef.current = null;
			const field = translationRef.current;
			if (saving || changingStatus || !savedFromField.current || !field) return;
			savedFromField.current = false;
			if (field.ownerDocument.activeElement === field.ownerDocument.body) field.focus();
			return;
		}
		const root = dialogRef.current;
		if (!root || !isTopmostOverlayDialog(root)) return;
		if (!root.contains(document.activeElement)) {
			const fallback = closeButtonRef.current ?? root;
			fallbackFocusRef.current = fallback;
			fallback.focus();
		}
		const field = translationRef.current;
		if (field && !field.disabled) {
			const stillOnFallback = document.activeElement === fallbackFocusRef.current;
			fallbackFocusRef.current = null;
			if (stillOnFallback) field.focus();
		}
	}, [compact, saving, changingStatus, dialogRef]);

	useEffect(() => {
		if (!compact) return;
		const containFocus = () => {
			const root = dialogRef.current;
			if (!root || !isTopmostOverlayDialog(root) || root.contains(document.activeElement)) return;
			const fallback = closeButtonRef.current ?? root;
			fallbackFocusRef.current = fallback;
			fallback.focus();
		};
		window.addEventListener("focusin", containFocus);
		return () => window.removeEventListener("focusin", containFocus);
	}, [compact, dialogRef]);

	const currentEntryId = useRef(entry.id);
	currentEntryId.current = entry.id;
	// Draft-only renders can precede the parent's updated query props.
	const latestEntry = useRef({ rendered: entry, saved: entry });
	if (latestEntry.current.rendered !== entry) latestEntry.current = { rendered: entry, saved: entry };
	// Saving an empty text leaves no translation; approving it here keeps the blank.
	const clearedEntryId = useRef<string | null>(null);
	const isCurrentProject = () => {
		const project = useProjectStore.getState().project;
		return !!project && draftProjectKey(project) === projectKey;
	};

	useEffect(() => {
		acknowledgeDraft(draftKey, entry.translation || "");
	}, [draftKey, entry.translation, saving]);
	useEffect(() => { setActionError(null); }, [entry.id]);

	const handleSave = (overwrite = false, force = false): Promise<boolean> => {
		if (!isCurrentProject()) return Promise.resolve(false);
		const id = entry.id;
		// The field is disabled while it saves, and a browser takes its focus then.
		const field = translationRef.current;
		savedFromField.current = !!field && field.ownerDocument?.activeElement === field;
		setActionError(null);
		return saveDraft(draftKey, entry.translation || "", async (text, expectedTranslation) => {
			if (!isCurrentProject()) throw new Error(t("detail.projectChanged"));
			const saved = await patchString(id, { translation: text, ...(expectedTranslation === undefined ? {} : { expected_translation: expectedTranslation }) });
			if (currentEntryId.current === id) latestEntry.current.saved = saved;
			clearedEntryId.current = text === "" ? id : null;
			if (isCurrentProject()) onRefetch(saved, entry);
		}, overwrite, force);
	};

	const handleRestore = (text: string) => {
		if (!isCurrentProject() || saving || changingStatus) return Promise.resolve(false);
		restoreDraft(draftKey, text, entry.translation);
		// An empty history version still needs a guarded write over a null translation.
		return handleSave(false, true);
	};

	const handleLoadLatest = () => loadLatestDraft(draftKey, async () => {
		if (!isCurrentProject()) throw new Error(t("detail.projectChanged"));
		const latest = await getString(entry.id);
		if (!isCurrentProject()) throw new Error(t("detail.projectChanged"));
		onRefetch();
		return latest.translation;
	});

	const handleStatusChange = async (status: StringStatus) => {
		// The buttons are not disabled meanwhile: that would take their focus.
		if (changingStatus) return;
		const id = entry.id;
		setChangingStatus(true);
		try {
			if (!(await handleSave()) || currentEntryId.current !== id || !isCurrentProject()) return;
			// Saving a dirty translation can change status before this second write.
			const previous = latestEntry.current.saved;
			// Reuse the draft conflict lifecycle even when only status is changing.
			if (!useDraftStore.getState().drafts[draftKey]) {
				editDraft(draftKey, previous.translation ?? "", previous.translation);
			}
			let refusal: unknown;
			const done = await saveDraft(draftKey, previous.translation ?? "", async () => {
				if (!isCurrentProject()) throw new Error(t("detail.projectChanged"));
				const blank = clearedEntryId.current === id && previous.translation == null && (status === "reviewed" || status === "approved");
				const saved = await patchString(id, { ...(blank ? { translation: "" } : {}), status, expected_translation: previous.translation })
					.catch((error: unknown) => { refusal = error; throw error; });
				if (currentEntryId.current === id) latestEntry.current.saved = saved;
				if (isCurrentProject()) onRefetch(saved, previous);
			}, false, true);
			// The text itself is saved, so its draft is gone with the reason in it.
			// A conflict stays there and has its own message.
			const conflict = useDraftStore.getState().drafts[draftKey]?.conflict;
			if (!done && refusal !== undefined && !conflict) throw refusal;
			setActionError(null);
		} catch (error) {
			if (currentEntryId.current === id) setActionError(error instanceof Error ? error.message : String(error));
		} finally { setChangingStatus(false); }
	};

	const charCount = Array.from(translation).length;
	const limitExceeded =
		entry.char_limit != null && charCount > entry.char_limit;
	const budgetHint = binaryBudgetHint(entry);
	const binarySlot = budgetHint.encoding;
	const srcSlotBytes = budgetHint.capacity;
	const trSlotBytes =
		binarySlot != null ? encodedByteLen(binarySlot, translation) : null;
	const binarySlotExceeded =
		srcSlotBytes != null && trSlotBytes != null && trSlotBytes > srcSlotBytes;

	const translationDescription = [
		`${fieldId}-help`,
		(actionError || draft?.error) && `${fieldId}-error`,
		draft?.conflict && `${fieldId}-conflict`,
		persistenceIssue && `${fieldId}-storage-error`,
		limitExceeded && `${fieldId}-limit-error`,
		binarySlotExceeded && `${fieldId}-slot-error`,
	].filter(Boolean).join(" ");

	const panel = (
		<aside ref={panelRef} className={clsx("relative border-l border-border overflow-hidden bg-surface flex flex-col", compact ? "w-[min(420px,92vw)] shadow-xl" : "w-[340px]")}>
			{/* Only the body scrolls, so the title and close control stay in view. */}
			<div className="shrink-0 px-3 py-1.5 border-b border-border flex justify-between items-center">
				<h3 className="text-caption font-semibold text-text">
					{t("detail.title")}
				</h3>
				<button
					ref={closeButtonRef}
					type="button"
					onClick={onClose}
					className="inline-flex size-7 items-center justify-center rounded text-text-muted hover:bg-surface-muted hover:text-text focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-fg"
					aria-label={t("detail.closeAria")}
				>
					<X size={16} aria-hidden={true} />
				</button>
			</div>

			<div className="min-h-0 flex-1 overflow-y-auto p-3 space-y-3">
				{Object.prototype.hasOwnProperty.call(entry.metadata ?? {}, "locust_stale_translation") && (
					<p className="text-caption text-warning bg-warning-muted rounded p-2">
						<strong>{t("validate.kind.staleLabel")}. </strong>{t("validate.kind.staleDetail")}
					</p>
				)}
				{(actionError || draft?.error) && <p id={`${fieldId}-error`} role="alert" className="text-caption text-danger break-words">{actionError || draft?.error}</p>}
				{draft?.conflict && <div className="text-caption">
					<p id={`${fieldId}-conflict`} role="alert" className="text-danger">{t("api.error.translationConflict")}</p>
					<div className="flex gap-3">
					<button type="button" disabled={saving || changingStatus} onClick={handleLoadLatest} className="underline">{t("detail.loadLatest")}</button>
					<button type="button" disabled={saving || changingStatus} onClick={() => handleSave(true)} className="underline">{t("detail.overwrite")}</button>
					</div>
				</div>}
                {persistenceIssue && <p id={`${fieldId}-storage-error`} role="alert" className="text-caption text-danger">{t("detail.draftStorageFailed")}</p>}
                {alternatives.length > 0 && <div className="text-caption text-warning">
                    <p>{t("detail.draftConflict")}</p>
                    {alternatives.map(alternative => <button key={alternative.revision} type="button" disabled={saving || changingStatus}
                        className="block w-full text-left border border-warning rounded p-1 mt-1 whitespace-pre-wrap break-words"
                        onClick={() => selectDraftAlternative(draftKey, alternative.revision)}>
                        {t("detail.draftRestore")}: {alternative.text.length ? alternative.text.slice(0, 100) : t("detail.draftEmpty")}
                    </button>)}
                </div>}
				{/* Source */}
				<div>
					<label htmlFor={`${fieldId}-source`} className="text-caption font-medium text-text-muted">
						{t("detail.source")}
					</label>
					<output id={`${fieldId}-source`} className="block mt-1 p-2 bg-surface-muted rounded font-mono text-body text-text select-all whitespace-pre-wrap">
						{entry.source}
					</output>
				</div>

				{/* Translation */}
				<div>
					<label htmlFor={`${fieldId}-translation`} className="text-caption font-medium text-text-muted">
						{t("detail.translation")}
					</label>
					<textarea
						ref={translationRef}
						id={`${fieldId}-translation`}
						aria-describedby={translationDescription}
						aria-invalid={limitExceeded || binarySlotExceeded || !!draft?.error || !!actionError || !!draft?.conflict}
						disabled={saving || changingStatus}
						value={translation}
						onFocus={() => openDraft(draftKey, translation, entry.translation)}
						onChange={(e) => editDraft(draftKey, e.target.value, entry.translation)}
						onBlur={(event) => {
							// Inspecting an unsaved draft must remain read-only.
							if (event?.relatedTarget && "closest" in event.relatedTarget
								&& (event.relatedTarget as Element).closest("[data-text-fit-preview]")) return;
							return handleSave();
						}}
						onKeyDown={(e) => {
							if (e.key === "Enter" && e.ctrlKey) handleSave();
						}}
						className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text focus:outline-none focus:ring-2 focus:ring-accent-fg resize-y min-h-[72px]"
						rows={4}
					/>
					<div
						id={`${fieldId}-help`}
						className={clsx(
							"text-caption mt-1",
							limitExceeded || binarySlotExceeded
								? "text-danger font-semibold"
								: "text-text-muted",
						)}
					>
						{t("detail.chars", { count: charCount })}
						{entry.char_limit != null && t("detail.charsLimit", { limit: entry.char_limit })}
						{binarySlot && srcSlotBytes != null && trSlotBytes != null && (
							<span className="ml-2">
								· {binarySlot} {trSlotBytes}/{srcSlotBytes} B
							</span>
						)}
						{binarySlot === "sjis" && (
							<span className="ml-2 text-text-muted font-normal">
								{t("detail.sjisNote")}
							</span>
						)}
						{budgetHint.grouped && <p className="mt-1">{t("detail.sharedBudget")}</p>}
						{budgetHint.expandable && !budgetHint.grouped && <p className="mt-1">{t("detail.expandableBudget")}</p>}
					</div>
				</div>

				{/* Status sits right below the translation so it stays above the fold. */}
				<fieldset>
					<legend className="text-caption font-medium text-text-muted">
						{t("detail.status")}
					</legend>
					<div className="flex gap-1.5 mt-1">
						{statusButtons.map((value) => (
							<button
								key={value}
								aria-pressed={entry.status === value}
								aria-disabled={changingStatus}
								onKeyDown={refuseHeldEnter}
								onClick={() => handleStatusChange(value)}
								className={clsx(
									"px-2.5 py-0.5 rounded-full text-caption font-medium transition-colors",
									entry.status === value
										? `${statusStyles[value].chip} ${statusStyles[value].text}`
										: "bg-surface hover:bg-surface-muted",
								)}
							>
								<StatusBadge status={value} />
							</button>
						))}
					</div>
				</fieldset>

				{/* Validation warnings */}
				{limitExceeded && (
					<div id={`${fieldId}-limit-error`} className="flex items-center gap-2 p-2 bg-danger-muted border border-danger rounded text-body text-danger">
						<AlertTriangle size={16} />
						{t("detail.exceedsLimit")}
					</div>
				)}
				{binarySlotExceeded && (
					<div id={`${fieldId}-slot-error`} className="flex items-center gap-2 p-2 bg-danger-muted border border-danger rounded text-body text-danger">
						<AlertTriangle size={16} />
						{t("detail.exceedsSlot", {
							slot: binarySlot ?? "",
							actual: trSlotBytes ?? 0,
							source: srcSlotBytes ?? 0,
						})}
					</div>
				)}

				{isTextFitEligible(entry) && <TextFitPreview key={projectKey} projectKey={projectKey} entry={entry} draft={translation} />}

				<MemorySuggestions projectKey={projectKey} entry={entry} sampleSources={sampleSources}
					busy={saving || changingStatus} onUse={text => {
						if (!isCurrentProject() || saving || changingStatus) return;
						editDraft(draftKey, text, entry.translation);
						// The text is saved when the field loses the focus.
						translationRef.current?.focus();
					}} />

				<StringHistory key={draftKey} projectKey={projectKey} entryId={entry.id}
					translation={entry.translation} busy={saving || changingStatus} onRestore={handleRestore} />

				{/* Metadata */}
				<div>
					<button
						onClick={() => setShowMeta(!showMeta)}
						className="flex items-center gap-1 text-caption font-medium text-text-muted hover:text-text"
					>
						{showMeta ? <ChevronDown size={14} /> : <ChevronRight size={14} />}
						{t("detail.metadata")}
					</button>
					{showMeta && (
						<dl className="mt-2 space-y-1 text-caption text-text">
							{entry.context && (
								<>
									<dt className="text-text-muted">{t("detail.context")}</dt>
									<dd>{entry.context}</dd>
								</>
							)}
							<dt className="text-text-muted">{t("detail.file")}</dt>
							<dd className="break-all">{entry.file_path}</dd>
							<dt className="text-text-muted">{t("detail.entryId")}</dt>
							<dd className="font-mono break-all">{entry.id}</dd>
							{entry.tags.length > 0 && (
								<>
									<dt className="text-text-muted">{t("detail.tags")}</dt>
									<dd className="flex gap-1 flex-wrap">
										{entry.tags.map((t) => (
											<span
												key={t}
												className="px-1.5 py-0.5 bg-surface-muted rounded"
											>
												{t}
											</span>
										))}
									</dd>
								</>
							)}
							{entry.provider_used && (
								<>
									<dt className="text-text-muted">{t("detail.provider")}</dt>
									<dd>{entry.provider_used}</dd>
								</>
							)}
							<dt className="text-text-muted">{t("detail.created")}</dt>
							<dd>{new Date(entry.created_at).toLocaleString()}</dd>
							{entry.translated_at && (
								<>
									<dt className="text-text-muted">
										{t("detail.translated")}
									</dt>
									<dd>{new Date(entry.translated_at).toLocaleString()}</dd>
								</>
							)}
						</dl>
					)}
				</div>
			</div>
		</aside>
	);
	return compact ? (
		<div ref={dialogRef} {...dialogProps} className="fixed inset-0 z-40 flex justify-end">
			<div data-detail-backdrop="" aria-hidden="true" className="absolute inset-0 bg-black/20" onClick={onClose} />
			{panel}
		</div>
	) : panel;
}
