import { useRef, useState } from "react";
import clsx from "clsx";
import { X, Replace, AlertCircle } from "lucide-react";
import { batchPatchStrings, getStrings, type StringEntry } from "../lib/api";
import { addLog } from "../stores/logStore";
import { addToast } from "../stores/toastStore";
import { useProjectStore } from "../stores/projectStore";
import { placeholderCheck, placeholderParts } from "../lib/placeholders";
import {
	useModalA11y,
	MODAL_BACKDROP_CLASS,
	MODAL_FOOTER_CLASS,
	modalPanelClass,
} from "../lib/modalA11y";
import { useT } from "../lib/i18n";

interface SearchReplaceModalProps {
	open: boolean;
	onClose: () => void;
	onDone?: () => void;
}

function countMatches(
	text: string,
	find: string,
	caseSensitive: boolean,
): number {
	if (!find) return 0;
	if (caseSensitive) {
		let n = 0;
		let i = 0;
		while ((i = text.indexOf(find, i)) !== -1) {
			n++;
			i += find.length;
		}
		return n;
	}
	const lower = text.toLowerCase();
	const f = find.toLowerCase();
	let n = 0;
	let i = 0;
	while ((i = lower.indexOf(f, i)) !== -1) {
		n++;
		i += f.length;
	}
	return n;
}

function replaceAll(
	text: string,
	find: string,
	replace: string,
	caseSensitive: boolean,
): string {
	if (!find) return text;
	if (caseSensitive) {
		return text.split(find).join(replace);
	}
	// Case-insensitive replace preserving original match casing is overkill —
	// use the provided replacement string for every hit.
	const re = new RegExp(find.replace(/[.*+?^${}()|[\]\\]/g, "\\$&"), "gi");
	return text.replace(re, () => replace);
}

/** The translation after the replacement. A tag or a variable that would no longer
 * be the one of the source stays as it is (`tagsKept`): it would stop the injection. */
function replaceKeepingTags(
	entry: StringEntry,
	find: string,
	replace: string,
	caseSensitive: boolean,
): { text: string; count: number; tagsKept: boolean } {
	const before = entry.translation ?? "";
	const count = countMatches(before, find, caseSensitive);
	if (!count) return { text: before, count, tagsKept: false };
	const format = useProjectStore.getState().project?.format_id ?? "";
	const tags = (text: string) => placeholderParts(text, format).filter((part) => part.token).map((part) => part.text);
	const sourceTags = tags(entry.source);
	const broken = (text: string) => {
		const { missing, extra } = placeholderCheck(sourceTags, tags(text));
		return missing.length + extra.length;
	};
	const already = broken(before);
	const all = replaceAll(before, find, replace, caseSensitive);
	if (broken(all) <= already) return { text: all, count, tagsKept: false };
	const parts = placeholderParts(before, format);
	const text = parts.map((part) => (part.token ? part.text : replaceAll(part.text, find, replace, caseSensitive))).join("");
	if (broken(text) > already) return { text: before, count: 0, tagsKept: true };
	const outside = parts.reduce((sum, part) => sum + (part.token ? 0 : countMatches(part.text, find, caseSensitive)), 0);
	return { text, count: outside, tagsKept: true };
}

export default function SearchReplaceModal({
	open,
	onClose,
	onDone,
}: SearchReplaceModalProps) {
	const t = useT();
	const [find, setFind] = useState("");
	const [replace, setReplace] = useState("");
	const [caseSensitive, setCaseSensitive] = useState(false);
	const [loading, setLoading] = useState(false);
	const [preview, setPreview] = useState<{
		entries: number;
		occurrences: number;
		outdated: number;
		tagsKept: number;
		reviewsLost: number;
		samples: { id: string; before: string; after: string }[];
	} | null>(null);
	const findRef = useRef<HTMLInputElement>(null);
	const { dialogRef, dialogProps, titleProps } = useModalA11y({
		open,
		ownEscape: false,
		initialFocusRef: findRef,
	});

	if (!open) return null;

	const loadMatches = async () => {
		const res = await getStrings({ search: find, limit: 50_000, offset: 0 });
		// Keep the backend's single-transaction batch limit. Refuse an incomplete
		// search instead of presenting a partial preview or silently replacing it.
		if (res.total > res.entries.length) {
			addToast("warning", t("replace.toast.incomplete", {
				loaded: res.entries.length,
				total: res.total,
			}));
			return null;
		}
		return res.entries;
	};

	// Saving marks a row as current. Its source changed and nobody checked it, so
	// it stays as it is and is only counted.
	const isOutdated = (entry: StringEntry) =>
		Object.prototype.hasOwnProperty.call(entry.metadata ?? {}, "locust_stale_translation");

	const runPreview = async () => {
		if (!find) {
			addToast("error", t("replace.toast.enterFind"));
			return;
		}
		setLoading(true);
		setPreview(null);
		try {
			const entries = await loadMatches();
			if (!entries) return;
			let entriesHit = 0;
			let outdated = 0;
			let tagsKept = 0;
			let reviewsLost = 0;
			let occurrences = 0;
			const samples: { id: string; before: string; after: string }[] = [];
			for (const e of entries) {
				const target = e.translation;
				if (!target) continue;
				if (countMatches(target, find, caseSensitive) === 0) continue;
				if (isOutdated(e)) {
					outdated++;
					continue;
				}
				const next = replaceKeepingTags(e, find, replace, caseSensitive);
				if (next.tagsKept) tagsKept++;
				if (next.count === 0) continue;
				entriesHit++;
				occurrences += next.count;
				if (next.text !== target && (e.status === "reviewed" || e.status === "approved")) reviewsLost++;
				if (samples.length < 5) {
					samples.push({
						id: e.id,
						before: target.slice(0, 120),
						after: next.text.slice(0, 120),
					});
				}
			}
			setPreview({ entries: entriesHit, occurrences, outdated, tagsKept, reviewsLost, samples });
			if (entriesHit === 0 && outdated === 0 && tagsKept === 0) {
				addToast("info", t("replace.toast.noMatches"));
			}
		} catch (err: unknown) {
			const msg = err instanceof Error ? err.message : String(err);
			addToast("error", t("replace.toast.previewFailed", { error: msg }));
		} finally {
			setLoading(false);
		}
	};

	const runReplace = async () => {
		if (!find) {
			addToast("error", t("replace.toast.enterFind"));
			return;
		}
		const reviewsShown = preview?.reviewsLost ?? 0;
		setLoading(true);
		setPreview(null);
		try {
			const entries = await loadMatches();
			if (!entries) return;
			let occurrences = 0;
			let outdated = 0;
			let tagsKept = 0;
			let reviewsLost = 0;
			const updates: { id: string; translation: string; expected_translation: string }[] = [];
			for (const e of entries) {
				if (!e.translation) continue;
				if (replaceAll(e.translation, find, replace, caseSensitive) === e.translation) continue;
				if (isOutdated(e)) {
					outdated++;
					continue;
				}
				const next = replaceKeepingTags(e, find, replace, caseSensitive);
				if (next.tagsKept) tagsKept++;
				if (next.text === e.translation) continue;
				updates.push({ id: e.id, translation: next.text, expected_translation: e.translation });
				occurrences += next.count;
				if (e.status === "reviewed" || e.status === "approved") reviewsLost++;
			}
			// There is no undo for a group of rows, so a lost review is never a surprise.
			if (reviewsLost > reviewsShown) {
				addToast("warning", t("replace.toast.checkFirst"));
				await runPreview();
				return;
			}
			const reportLeft = () => {
				if (outdated) addToast("info", t("replace.outdated", { count: outdated }));
				if (tagsKept) addToast("info", t("replace.tagsKept", { count: tagsKept }));
			};
			if (updates.length === 0) {
				if (!outdated && !tagsKept) addToast("info", t("replace.toast.nothing"));
				reportLeft();
				return;
			}
			const result = await batchPatchStrings(updates, "search-replace");
			const partial = result.applied !== updates.length || result.conflicts.length > 0;
			const summary = result.conflicts.length
				? t("replace.toast.conflicts", {
					applied: result.applied,
					requested: result.requested,
					conflicts: result.conflicts.length,
				})
				: partial
					? t("replace.toast.replacedSkipped", {
						applied: result.applied,
						requested: result.requested,
						skipped: result.skipped,
					})
					: t("replace.toast.replaced", { applied: result.applied, occurrences });
			addToast(partial ? "warning" : "success", summary);
			reportLeft();
			addLog(
				partial ? "warning" : "info",
				partial ? summary : t("activity.replace.completed", {
					applied: t("activity.replace.applied", { count: result.applied, requested: result.requested }),
					count: occurrences,
				}),
				find.length > 40 ? `${find.slice(0, 40)}…` : find,
				"replace",
			);
			onDone?.();
			if (!partial) onClose();
		} catch (err: unknown) {
			const msg = err instanceof Error ? err.message : String(err);
			addToast("error", t("replace.toast.replaceFailed", { error: msg }));
			addLog("error", t("activity.replace.failed"), msg, "replace");
		} finally {
			setLoading(false);
		}
	};

	return (
		<div className={MODAL_BACKDROP_CLASS}>
			<div
				ref={dialogRef}
				{...dialogProps}
				className={modalPanelClass("max-w-lg max-h-[calc(100vh-2rem)] flex flex-col my-4")}
			>
				<header className="flex justify-between items-center shrink-0 p-6 border-b border-border">
					<h2
						{...titleProps}
						className="text-section font-bold flex items-center gap-2"
					>
						<Replace size={18} /> {t("replace.title")}
					</h2>
					<button
						type="button"
						aria-label={t("common.close")}
						onClick={onClose}
						className="text-text-muted hover:text-text"
					>
						<X size={20} />
					</button>
				</header>

				<div className="flex-1 min-h-0 overflow-y-auto p-6 space-y-3">
					<div>
						<label htmlFor="replace-find" className="text-body font-medium">{t("replace.find")}</label>
						<input
							id="replace-find"
							disabled={loading}
							ref={findRef}
							value={find}
							onChange={(e) => {
								setFind(e.target.value);
								setPreview(null);
							}}
							className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg font-mono"
							placeholder={t("replace.findPlaceholder")}
						/>
					</div>
					<div>
						<label htmlFor="replace-with" className="text-body font-medium">{t("replace.replaceWith")}</label>
						<input
							id="replace-with"
							disabled={loading}
							value={replace}
							onChange={(e) => {
								setReplace(e.target.value);
								setPreview(null);
							}}
							className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg font-mono"
							placeholder={t("replace.replacePlaceholder")}
						/>
					</div>

					<label className="flex items-center gap-2 text-body cursor-pointer">
						<input
							className="border border-border bg-surface text-text accent-accent focus:outline-none focus:ring-2 focus:ring-accent-fg"
							type="checkbox"
							checked={caseSensitive}
							onChange={(e) => {
								setCaseSensitive(e.target.checked);
								setPreview(null);
							}}
						/>
						{t("replace.caseSensitive")}
					</label>

					<p className="text-caption text-text-muted flex items-start gap-1">
						<AlertCircle size={12} className="mt-0.5 shrink-0" />
						{t("replace.hint")}
					</p>

					{preview && (
						<div className="text-body border border-border rounded p-3 bg-surface-muted">
							<p>
								{t("replace.preview", {
									entries: preview.entries,
									occurrences: preview.occurrences,
								})}
							</p>
							{preview.outdated > 0 && (
								<p className="mt-1 text-caption text-text-muted">{t("replace.outdated", { count: preview.outdated })}</p>
							)}
							{preview.tagsKept > 0 && (
								<p className="mt-1 text-caption text-text-muted">{t("replace.tagsKept", { count: preview.tagsKept })}</p>
							)}
							{preview.reviewsLost > 0 && (
								<p className="mt-1 text-caption text-warning">{t("replace.reviewsLost", { count: preview.reviewsLost })}</p>
							)}
							{preview.samples.length > 0 && (
								<ul className="mt-2 space-y-2 text-caption font-mono max-h-32 overflow-y-auto">
									{preview.samples.map((s) => (
										<li
											key={s.id}
											className="border-t border-border pt-1"
										>
											<div className="text-text-muted truncate">{s.id}</div>
											<div className="text-danger truncate">
												− {s.before}
											</div>
											<div className="text-success truncate">
												+ {s.after}
											</div>
										</li>
									))}
								</ul>
							)}
						</div>
					)}
				</div>

				<footer className={clsx(MODAL_FOOTER_CLASS, "shrink-0 bg-surface rounded-b-lg")}>
					<button
						onClick={onClose}
						className="px-3 py-2 text-body rounded border border-border bg-surface text-text hover:bg-surface-muted"
					>
						{t("common.cancel")}
					</button>
					<button
						onClick={() => {
							void runPreview();
						}}
						disabled={loading || !find}
						className="px-3 py-2 text-body rounded border border-border bg-surface text-text hover:bg-surface-muted disabled:opacity-50"
					>
						{loading ? "…" : t("replace.previewBtn")}
					</button>
					<button
						onClick={() => {
							void runReplace();
						}}
						disabled={loading || !find}
						className="px-4 py-2 text-body font-medium rounded border border-danger bg-danger-muted hover:bg-danger-muted/80 disabled:opacity-50 text-danger"
					>
						{loading ? t("replace.replacing") : t("replace.replaceAll")}
					</button>
				</footer>
			</div>
		</div>
	);
}
