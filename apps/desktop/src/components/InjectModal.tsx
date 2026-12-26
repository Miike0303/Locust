import { IS_TAURI } from "../lib/runtime";
import { ApiError } from "../lib/apiError";
import { useEffect, useMemo, useState, useSyncExternalStore } from "react";
import { queryClient } from "../lib/queryClient";
import { draftProjectKey, useDraftStore } from "../stores/draftStore";
import { refusedEdits } from "../lib/unsavedEdits";
import { X, FolderOpen, FileCheck, AlertCircle, Package } from "lucide-react";
import { useNavigate } from "react-router-dom";
import {
	inject,
	registerLang,
	validate,
	type MultiLangReport,
	type ProjectStats,
	type RegisterLangReport,
} from "../lib/api";
import {
	availableInjectModes,
	coerceInjectMode,
	defaultInjectMode,
	type InjectUiMode,
} from "../lib/injectModes";
import { lettersWithoutFont } from "../lib/fontCoverage";
import {
	classifyInjectReport,
	collectFilesWritten,
	collectInjectWarnings,
	injectionRecoveryPath,
	isRedundantBackupRemoved,
	collectSkipReasons,
	skipReasonLabel,
	injectToastLevel,
	outcomeRecordingIssues,
	shouldOfferPackAfterInject,
	sumFilesModified,
	sumStringsSkipped,
	sumStringsWritten,
} from "../lib/injectOutcome";
import { languageCode, languageLabel, languageOptions } from "../lib/languages";
import {
	loadRegLabelOverride,
	rememberRegLabelOverride,
} from "../lib/registerLangPrefs";
import FileActivityLine, { CancelInjection } from "./FileActivity";
import { useProjectStore } from "../stores/projectStore";
import { addLog } from "../stores/logStore";
import { addToast } from "../stores/toastStore";
import {
	useModalA11y,
	MODAL_BACKDROP_CLASS,
	MODAL_HEADER_CLASS,
	MODAL_BODY_CLASS,
	MODAL_FOOTER_CLASS,
	modalPanelClass,
} from "../lib/modalA11y";
import { localizeApiError } from "../lib/apiError";
import { operationalShortcutTarget } from "../lib/settingsNav";
import { readTranslationTarget } from "../lib/translationDefaults";
import { useT, type TranslateFn, type TranslateKey } from "../lib/i18n";

const INJECT_LANG_KEY = "locust.inject.langs";
const FOCUS_RING = "focus:outline-none focus:ring-2 focus:ring-accent-fg";

/** The project's translation target, then that of the last game, the last injected language and Spanish. */
function defaultInjectLanguages(projectKey: string): string[] {
	const target = readTranslationTarget(projectKey);
	const code = languageCode(String(target ?? ""));
	if (code) return [code];
	try {
		const saved = JSON.parse(localStorage.getItem(INJECT_LANG_KEY) || "null") as unknown;
		if (Array.isArray(saved) && typeof saved[0] === "string" && saved[0]) return [saved[0]];
	} catch {
		/* ignore */
	}
	return ["es"];
}

/** Catalog name for a backend mode; an unknown mode stays as reported. */
function injectModeName(mode: string, t: TranslateFn): string {
	return mode === "replace" ? t("activity.inject.modeReplace")
		: mode === "add" ? t("activity.inject.modeAdd")
		: mode === "direct" ? t("activity.inject.modeDirect") : mode;
}

// The native backend returns actual per-language roots for Add/Replace.
// Optional for compatibility with reports that do not include this field.
type NativeInjectReport = MultiLangReport & {
	injected_roots?: Record<string, string>;
};

interface InjectModalProps {
	open: boolean;
	onClose: () => void;
	/** Optional: open Patch modal on Pack after a recorded injection. */
	onOpenPack?: (backupId?: string, language?: string) => void;
}

export default function InjectModal({
	open,
	onClose,
	onOpenPack,
}: InjectModalProps) {
	const t = useT();
	const navigate = useNavigate();
	const { project } = useProjectStore();
	// Read the Editor's cached counts without fetching or changing query options.
	const statsKey = ["stats", project ? draftProjectKey(project) : ""];
	const readStats = () => queryClient.getQueryData<ProjectStats>(statsKey);
	const stats = useSyncExternalStore(
		(onChange) => queryClient.getQueryCache().subscribe(onChange),
		readStats,
		readStats,
	);
	const countUnsaved = () => refusedEdits(useDraftStore.getState().drafts, project ? draftProjectKey(project) : "").length;
	const unsavedEdits = useSyncExternalStore(useDraftStore.subscribe, countUnsaved, countUnsaved);
	const { dialogRef, dialogProps, titleProps } = useModalA11y({
		open: open && !!project,
		ownEscape: false,
	});
	const injectModes = useMemo(
		() => availableInjectModes(project?.supported_modes),
		[project?.supported_modes],
	);
	const [mode, setMode] = useState<InjectUiMode>(() =>
		defaultInjectMode(project?.supported_modes, project?.format_id),
	);
	// Another format starts from its own default; only an explicit Direct stays.
	useEffect(() => {
		setMode((m) => (m === "direct" ? m : defaultInjectMode(project?.supported_modes, project?.format_id)));
	}, [project?.format_id]);
	// When project/format modes change, drop illegal selections (e.g. Add on Unity).
	useEffect(() => {
		setMode((m) => coerceInjectMode(m, project?.supported_modes, project?.format_id));
	}, [project?.supported_modes, project?.format_id]);
	const [selectedLangs, setSelectedLangs] = useState<string[]>(() => defaultInjectLanguages(project ? draftProjectKey(project) : ""));
	const [outputDir, setOutputDir] = useState("");
	const [loading, setLoading] = useState(false);
	const [result, setResult] = useState<NativeInjectReport | null>(null);
	const [capacityRecovery, setCapacityRecovery] = useState<{ projectKey: string; message: string } | null>(null);
	const [lettersMissing, setLettersMissing] = useState<string[]>([]);
	const [regLoading, setRegLoading] = useState(false);
	const [regReports, setRegReports] = useState<
		{ lang: string; label: string; report: RegisterLangReport }[]
	>([]);
	// A completed report belongs to this visit. Keep an in-flight operation
	// alive when hidden, then clear its result before the next visit.
	useEffect(() => {
		if (!open && !loading && !regLoading) {
			setResult(null);
			setCapacityRecovery(null);
			setRegReports([]);
		}
	}, [open, loading, regLoading]);
	// The modal stays mounted: on each visit, take a translation target chosen since
	// the last one. Never while an operation from the previous visit is still running.
	useEffect(() => {
		if (!open || loading || regLoading) return;
		setSelectedLangs((current) => {
			const next = defaultInjectLanguages(project ? draftProjectKey(project) : "");
			return current.join(",") === next.join(",") ? current : next;
		});
		// Only the open transition re-derives the default; later renders keep the user's choice.
	}, [open]);
	/** Optional UI label override (CLI `--label`) of each language edited in this visit. */
	const [regLabels, setRegLabels] = useState<Record<string, string>>({});
	const regLabelFor = (code: string) => regLabels[code] ?? loadRegLabelOverride(code);
	/** After Add inject, also run register-lang for RPG Maker multi-lang UI. */
	const [autoRegisterAfterInject, setAutoRegisterAfterInject] = useState(() => {
		try {
			return localStorage.getItem("locust.inject.autoRegister") === "1";
		} catch {
			return false;
		}
	});

	const setRegLabelAndRemember = (code: string, value: string) => {
		setRegLabels((labels) => ({ ...labels, [code]: value }));
		rememberRegLabelOverride(code, value);
	};

	const toggleLang = (code: string) => {
		setSelectedLangs([code]);
	};

	const defaultLabelFor = (code: string) => languageLabel(code);

	/** Resolve menu label for register-lang. */
	const labelForRegister = (code: string) =>
		regLabelFor(code).trim() || defaultLabelFor(code);

	if (!open || !project) return null;

	const handlePickFolder = async () => {
		if (IS_TAURI) {
			const { open: openDialog } = await import("@tauri-apps/plugin-dialog");
			const selected = await openDialog({
				title: t("inject.dialog.outputFolder"),
				directory: true,
			});
			if (typeof selected === "string") setOutputDir(selected);
		} else {
			const path = prompt(t("inject.prompt.outputFolder"));
			if (path) setOutputDir(path);
		}
	};

	const canInject =
		selectedLangs.length > 0 &&
		(mode === "direct" ||
			mode === "add" ||
			(mode === "replace" && outputDir.trim() !== ""));

	const isRpgMaker =
		project.format_id === "rpgmaker-mv" ||
		project.format_id === "rpgmaker-mz" ||
		project.format_id.startsWith("rpgmaker");
	const registrationMode = result?.mode ?? mode;
	const canRegisterLang = isRpgMaker && registrationMode === "add";
	const registrationHint = canRegisterLang ? null : t(
		registrationMode === "direct"
			? "inject.registerDirectHint"
			: "inject.registerAddOnlyHint",
	);

	const runRegisterLang = async (quiet = false): Promise<boolean> => {
		if (!canRegisterLang) return false;
		if (selectedLangs.length === 0) {
			if (!quiet) addToast("error", t("inject.toast.selectLangRegister"));
			return false;
		}
		setRegLoading(true);
		setRegReports([]);
		const done: { lang: string; label: string; report: RegisterLangReport }[] =
			[];
		try {
			for (const code of selectedLangs) {
				const label = labelForRegister(code);
				const report = await registerLang({
					game_path: project.path,
					lang: code,
					label,
				});
				done.push({ lang: code, label, report });
				addLog(
					"info",
					t("activity.inject.registered", { code, label }),
					`plugins_js=${report.plugins_js} iavra=${report.iavra_languages} visumz=${report.visumz_options} maps=${report.maps_patched?.length ?? 0}` +
						(report.notes?.length ? `\n${report.notes.join("\n")}` : ""),
					"inject",
				);
			}
			setRegReports(done);
			const anyChange = done.some(
				(d) =>
					d.report.plugins_js ||
					d.report.iavra_languages ||
					d.report.visumz_options ||
					(d.report.maps_patched?.length ?? 0) > 0,
			);
			if (anyChange) {
				addToast(
					"success",
					t("inject.toast.registered", { count: done.length }),
				);
			} else {
				addToast(
					"warning",
					t("inject.toast.noPatterns"),
					8000,
				);
			}
			return anyChange;
		} catch (err: unknown) {
			const msg = err instanceof Error ? err.message : String(err);
			addLog("error", t("activity.inject.registerFailed"), msg, "inject");
			addToast("error", t("inject.toast.registerFailed", { error: msg }));
			return false;
		} finally {
			setRegLoading(false);
		}
	};

	const handleRegisterLang = async () => {
		await runRegisterLang(false);
	};

	const handleInject = async () => {
		if (mode === "replace" && !outputDir.trim()) {
			addToast("error", t("inject.toast.selectOutput"));
			return;
		}
		if (selectedLangs.length === 0) {
			addToast("error", t("inject.toast.selectLang"));
			return;
		}
		try {
			localStorage.setItem(INJECT_LANG_KEY, JSON.stringify(selectedLangs));
		} catch {
			/* ignore */
		}

		setLoading(true);
		setResult(null);
		setCapacityRecovery(null);
		setLettersMissing([]);
		try {
			try {
				const pre = await validate();
				setLettersMissing(lettersWithoutFont(pre));
				const binary = pre.validation.by_kind?.ExceedsBinarySlot ?? 0;
				if (binary > 0) {
					setCapacityRecovery({ projectKey: draftProjectKey(project), message: t("inject.toast.binarySlots", { count: binary }) });
					addToast(
						"warning",
						t("inject.toast.binarySlots", { count: binary }),
						8000,
					);
					addLog(
						"warning",
						t("activity.inject.preflight", { count: binary }),
						t("activity.inject.detail.preflight"),
						"inject",
					);
				}
			} catch {
				/* validate optional */
			}

			const isDirect = mode === "direct";
			const report: NativeInjectReport = await inject({
				project_path: project.path,
				format_id: project.format_id,
				mode: isDirect ? undefined : mode,
				languages: selectedLangs,
				output_dir: mode === "replace" ? outputDir.trim() || undefined : undefined,
				direct: isDirect,
				...(mode === "replace" ? { require_binary_slot_fit: true } : {}),
			});
			setResult(report);

			const outcome = classifyInjectReport(report);
			const written = sumStringsWritten(report);
			const warnings = collectInjectWarnings(report);
			const filesWritten = collectFilesWritten(report);
			// Labels come from the catalog; paths, warnings and errors stay raw diagnostics.
			const destInfo = isDirect
				? t("activity.inject.detail.direct", { path: project.path }) +
					(report.backup_path ? `\n${t("inject.backup", { path: report.backup_path })}` : "")
				: mode === "replace"
					? Object.entries(report.injected_roots ?? {}).map(([lang, path]) =>
						t("inject.copyDestination", { lang, path }),
					).join("\n")
					: t("activity.inject.detail.add", { path: project.path });
			const failDetail = report.languages_failed?.length
				? t("activity.inject.detail.failed", { list: report.languages_failed.map(([l, e]) => `${l}: ${e}`).join(", ") })
				: t("activity.inject.detail.noFailures");
			const warnDetail = warnings.length
				? `\n${t("activity.inject.detail.warnings")}\n${warnings.map((w) => `- ${w}`).join("\n")}`
				: "";
			const filesDetail = filesWritten.length
				? `\n${t("activity.inject.detail.files")}\n${filesWritten.map((f) => `- ${f}`).join("\n")}`
				: "";

			addLog(
				outcome === "empty" ? "error" : outcome === "partial" ? "warning" : "info",
				t(
					outcome === "unchanged" ? "activity.inject.unchanged"
						: outcome === "empty" ? "activity.inject.empty"
						: outcome === "partial" ? "activity.inject.partial"
						: "activity.inject.complete",
					{
						languages: report.languages_processed.join(", ") || t("inject.selectedNone"),
						mode: injectModeName(report.mode, t),
					},
				),
				`${destInfo}\n${t("activity.inject.detail.written", { written })}\n${failDetail}${warnDetail}${filesDetail}`,
				"inject",
			);

			const toastLevel = injectToastLevel(outcome);
			const toastMsg =
				outcome === "unchanged"
					? t("inject.toast.unchanged")
					: outcome === "empty"
					? report.languages_failed?.length
						? t("inject.toast.failed", { error: localizeApiError(report.languages_failed[0][1]) })
						: t("inject.toast.nothingWritten")
					: outcome === "partial"
						? t("inject.toast.partial", {
								written,
								failed: report.languages_failed?.length ?? 0,
						  })
						: isDirect
							? t("inject.toast.direct", { count: written })
							: t("inject.toast.injected", {
									count: report.languages_processed.length,
							  });
			addToast(toastLevel, toastMsg);

			// Registration rewrites game files, invalidating Direct recording hashes.
			// Keep the stored preference, but only apply it to Add injections.
			// Skip when nothing was written — registering a language with no text is noise.
			if (mode === "add" && autoRegisterAfterInject && isRpgMaker && written > 0) {
				await runRegisterLang(true);
			}
		} catch (err: unknown) {
			const msg = err instanceof Error ? err.message : String(err);
			if (err instanceof ApiError && err.key === "api.error.injectionCancelled") {
				addLog("info", msg, undefined, "inject");
				addToast("info", msg);
				return;
			}
			if (err instanceof ApiError && err.key === "api.error.binarySlotCapacity") {
				setCapacityRecovery({ projectKey: draftProjectKey(project), message: msg });
			}
			// Keep this newly localized refusal's diagnostic raw without changing other families.
			const detail = err instanceof ApiError && err.key === "api.error.yurisEncodingRefused"
				? err.raw : msg;
			addLog("error", t("activity.inject.failed"), detail, "inject");
			addToast("error", t("inject.toast.failed", { error: msg }));
		} finally {
			setLoading(false);
		}
	};

	const reviewOversized = () => {
		const currentProject = useProjectStore.getState().project;
		if (!capacityRecovery || !currentProject || draftProjectKey(currentProject) !== capacityRecovery.projectKey) return;
		const search = new URLSearchParams({ kind: "ExceedsBinarySlot", project: capacityRecovery.projectKey });
		onClose();
		navigate(`/qa?${search}`);
	};

	const gameName =
		project.path.split(/[\\/]/).filter(Boolean).pop() ?? project.name;
	const isDirectResult = result?.mode === "direct";
	const resultKind = result ? classifyInjectReport(result) : null;
	const resultDiagnostics = result ? collectInjectWarnings(result) : [];
	const resultWarnings = resultDiagnostics.filter((message) => !injectionRecoveryPath(message) && !isRedundantBackupRemoved(message));
	const removedRedundantBackup = resultDiagnostics.some(isRedundantBackupRemoved);
	const recoveryPaths = [...new Set(resultDiagnostics.map(injectionRecoveryPath).filter((path): path is string => path !== null))];
	const resultFiles = result ? collectFilesWritten(result) : [];
	const resultRecording = result ? outcomeRecordingIssues(result) : [];
	const resultWritten = result ? sumStringsWritten(result) : 0;
	const resultSkips = result ? collectSkipReasons(result) : [];
	const offerPack =
		Boolean(result) && shouldOfferPackAfterInject(result!);

	return (
		<div className={MODAL_BACKDROP_CLASS}>
			<div
				ref={dialogRef}
				{...dialogProps}
				className={modalPanelClass("max-w-lg")}
			>
				<header className={`${MODAL_HEADER_CLASS} flex justify-between items-center px-6 pt-6 pb-4`}>
					<h2 {...titleProps} className="text-section font-bold">
						{t("inject.title")}
					</h2>
					<button
						type="button"
						onClick={onClose}
						aria-label={t("common.close")}
						className={`rounded text-text-muted hover:text-text ${FOCUS_RING}`}
					>
						<X size={20} />
					</button>
				</header>

				{!result ? (
					<div className={`${MODAL_BODY_CLASS} px-6 pb-6 space-y-4`}>
						<div>
							<label htmlFor="inject-mode" className="text-body font-medium">{t("inject.mode")}</label>
							<select
								id="inject-mode"
								value={mode}
								onChange={(e) => setMode(e.target.value as InjectUiMode)}
								className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
							>
								{injectModes.includes("replace") && (
									<option value="replace">
										{t("inject.mode.replace")}
									</option>
								)}
								{injectModes.includes("add") && (
									<option value="add">
										{t("inject.mode.add")}
									</option>
								)}
								{injectModes.includes("direct") && (
									<option value="direct">
										{t("inject.mode.direct")}
									</option>
								)}
							</select>
							<p className="text-caption text-text-muted mt-1">
								{mode === "replace" && <>
									{project.format_id === "godot-dialogic" ? t("inject.archiveOnly") : t("inject.hint.replace", { gameName })}
									<span className="block mt-0.5">{t("inject.hint.binarySlotFit")}</span>
								</>}
								{mode === "add" && t("inject.hint.add")}
								{mode === "direct" && t("inject.hint.direct")}
								{!injectModes.includes("add") && (
									<span className="block mt-0.5">
										{t("inject.hint.noAdd")}
									</span>
								)}
							</p>
						</div>

						{mode === "direct" && (
							<div className="p-3 bg-warning-muted border border-warning rounded text-body text-warning space-y-1">
								<p className="font-medium flex items-center gap-1.5">
									<AlertCircle size={16} /> {t("inject.direct.warnTitle")}
								</p>
								<ul className="list-disc pl-5 text-caption space-y-0.5">
									<li>
										{t("inject.direct.li1")}
									</li>
									<li>
										{t("inject.direct.li2")}
									</li>
									<li>
										{t("inject.direct.li3")}
									</li>
								</ul>
							</div>
						)}

						<div>
							<div id="inject-languages" className="text-body font-medium">
								{t("inject.languages")}
								{mode === "direct" && (
									<span className="font-normal text-text-muted">
										{" "}
										{t("inject.recordingKey")}
									</span>
								)}
							</div>
							<div role="radiogroup" aria-labelledby="inject-languages" className="mt-1 grid grid-cols-3 gap-2 p-2 border border-border rounded bg-surface-muted">
								{languageOptions(selectedLangs[0] ?? "").map((l) => (
									<label
										key={l.code}
										className="flex items-center gap-1 text-body cursor-pointer"
									>
										<input
											type="radio"
											className={FOCUS_RING}
											name="inject-target-language"
											checked={selectedLangs.includes(l.code)}
											onChange={() => toggleLang(l.code)}
										/>
										<span>{l.label}</span>
									</label>
								))}
							</div>
							<p className="text-caption text-text-muted mt-1">
								{t("inject.selected", {
									langs:
										selectedLangs.length === 0
											? t("inject.selectedNone")
											: selectedLangs.map(languageLabel).join(", "),
								})}
								<span className="block mt-0.5">
									{t("inject.multiRecording")}
								</span>
							</p>
						</div>

						{mode === "replace" && (
							<div>
								<label htmlFor="inject-output-folder" className="text-body font-medium">
									{t("inject.outputFolder")} <span className="text-danger">*</span>
								</label>
								<div className="flex gap-2 mt-1">
									<input
										id="inject-output-folder"
										value={outputDir}
										onChange={(e) => setOutputDir(e.target.value)}
										placeholder={t("inject.outputPlaceholder")}
										className="flex-1 p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
									/>
									<button
										onClick={handlePickFolder}
										className={`px-3 py-2 bg-surface-muted text-text hover:bg-surface rounded text-body transition-colors ${FOCUS_RING}`}
										title={t("inject.browseTitle")}
									>
										<FolderOpen size={16} />
									</button>
								</div>
								{!outputDir.trim() && (
									<p className="flex items-center gap-1 text-caption text-warning mt-1">
										<AlertCircle size={12} />
										{t("inject.outputRequired")}
									</p>
								)}
								{outputDir.trim() && (
									<p className="text-caption text-text-muted mt-1">
										{t("inject.willCreate", {
											path: `${outputDir}/${gameName}-${selectedLangs[0] || "lang"}/`,
										})}
									</p>
								)}
							</div>
						)}

						<div className="pt-2 flex items-center gap-3 text-caption text-text-muted">
							<FileCheck size={14} />
							<span>
								{t("inject.source", { name: project.name, format: project.format_id })}
							</span>
						</div>

						{stats?.translated === 0 && stats.approved === 0 && stats.reviewed === 0 && (
							<p role="status" className="p-3 bg-warning-muted border border-warning rounded text-body text-warning">
								{t("inject.noTranslations")}
							</p>
						)}

						{unsavedEdits > 0 && (
							<p role="status" className="p-3 bg-warning-muted border border-warning rounded text-body text-warning">
								{t("inject.unsavedEdits", { count: unsavedEdits })}
							</p>
						)}

						{isRpgMaker && (
							<div className="pt-1 border-t border-border space-y-2">
								<p id="inject-register-mode-hint" className="text-caption text-text-muted">
									{registrationHint ?? t("inject.rpgHint")}
								</p>
								<label className="flex items-center gap-2 text-caption text-text-muted cursor-pointer">
									<input
										type="checkbox"
										className={FOCUS_RING}
										checked={autoRegisterAfterInject}
										disabled={!canRegisterLang}
										aria-describedby={!canRegisterLang ? "inject-register-mode-hint" : undefined}
										onChange={(e) => {
											const on = e.target.checked;
											setAutoRegisterAfterInject(on);
											try {
												localStorage.setItem(
													"locust.inject.autoRegister",
													on ? "1" : "0",
												);
											} catch {
												/* ignore */
											}
										}}
									/>
									{t("inject.autoRegister")}
								</label>
								{selectedLangs.length === 1 && (
									<div>
										<label htmlFor="inject-menu-label" className="text-caption font-medium text-text-muted">
											{t("inject.menuLabel")}
										</label>
										<input
											id="inject-menu-label"
											type="text"
											value={regLabelFor(selectedLangs[0])}
											onChange={(e) => setRegLabelAndRemember(selectedLangs[0], e.target.value)}
											placeholder={defaultLabelFor(selectedLangs[0])}
											className="w-full mt-0.5 p-1.5 text-body border border-border rounded bg-surface text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
										/>
										<p className="text-caption text-text-muted mt-0.5">
											{t("inject.menuLabelHint", {
												label: defaultLabelFor(selectedLangs[0]),
											})}
										</p>
									</div>
								)}

								{regReports.length > 0 && (
									<div className="text-caption text-accent-fg space-y-0.5">
										{regReports.map(({ lang, label, report }) => (
											<p key={lang}>
												{t("inject.regReport", {
													lang,
													label,
													plugins: report.plugins_js ? t("common.yes") : t("common.no"),
													maps: report.maps_patched?.length ?? 0,
												})}
											</p>
										))}
									</div>
								)}
							</div>
						)}
					</div>
				) : (
					<div className={`${MODAL_BODY_CLASS} px-6 pb-6 space-y-4`}>
						<div
							className={
								resultKind === "unchanged"
									? "p-3 bg-sky-50 dark:bg-sky-950/30 border border-sky-200 dark:border-sky-800 rounded text-body"
									: resultKind === "empty"
									? "p-3 bg-danger-muted border border-danger rounded text-body"
									: resultKind === "partial"
										? "p-3 bg-warning-muted border border-warning rounded text-body"
										: "p-3 bg-success-muted border border-success rounded text-body"
							}
						>
							<p
								className={
									resultKind === "unchanged"
										? "font-medium text-sky-800 dark:text-sky-200"
										: resultKind === "empty"
										? "font-medium text-danger"
										: resultKind === "partial"
											? "font-medium text-warning"
											: "font-medium text-success"
								}
							>
								{resultKind === "unchanged"
									? t("inject.injectionUnchanged")
									: resultKind === "empty"
									? t("inject.injectionEmpty")
									: resultKind === "partial"
										? t("inject.injectionPartial")
										: t("inject.injectionComplete")}
							</p>
							<p className="text-body mt-1 opacity-90">
								{t("inject.languagesLine", {
									langs: result.languages_processed.join(", ") || t("inject.selectedNone"),
								})}
							</p>
							<p className="text-body opacity-90">
								{t("inject.modeLine", { mode: injectModeName(result.mode, t) })}
							</p>
							<p className="text-body opacity-90">
								{t("inject.stringsWritten", {
									written: resultWritten,
									files: sumFilesModified(result),
									skipped: sumStringsSkipped(result),
								})}
							</p>
							{isDirectResult && result.backup_path && (
								<p className="text-caption mt-1 break-all opacity-90">
									{t("inject.backup", { path: result.backup_path })}
								</p>
							)}
							{result.mode === "replace" && Object.entries(result.injected_roots ?? {}).map(([lang, path]) => (
								<p key={lang} className="text-body break-all opacity-90">
									{t("inject.copyDestination", { lang, path })}
								</p>
							))}
							{result.reports && Object.keys(result.reports).length > 0 && (
								<div className="mt-2 space-y-1">
									{Object.entries(result.reports).map(([lang, report]) => (
										<p key={lang} className="text-caption opacity-80">
											{t("inject.langReport", {
												lang,
												written:
													(report as { strings_written?: number })
														.strings_written ?? 0,
												files:
													(report as { files_modified?: number })
														.files_modified ?? 0,
											})}
										</p>
									))}
								</div>
							)}
						</div>

						{resultSkips.length > 0 && (
                            <div className="p-3 bg-surface-muted rounded text-body">
                                <p className="font-medium">{t("inject.skipReasons")}</p>
                                <ul>{resultSkips.map(({lang, reason, count}) => {
                                    const label = skipReasonLabel(reason);
                                    return <li key={`${lang}:${reason}`}>{lang && `${lang}: `}{t(label.key, label.vars)}: {count}</li>;
                                })}</ul>
                            </div>
                        )}
						{resultFiles.length > 0 && (
							<div className="p-3 bg-surface-muted border border-border rounded text-body">
								<p className="font-medium text-text">
									{t("inject.filesWritten")}
								</p>
								<ul className="mt-1 space-y-0.5 text-caption text-text-muted break-all">
									{resultFiles.map((path) => (
										<li key={path}>{path}</li>
									))}
								</ul>
							</div>
						)}

						{recoveryPaths.length > 0 && (
							<div className="p-3 bg-surface-muted border border-border rounded text-body text-text">
								<p className="font-medium">{t("inject.recoveryOriginals")}</p>
								<p className="text-caption mt-1">{t("inject.recoveryOriginalsHint")}</p>
								<ul className="mt-1 text-caption break-all">{recoveryPaths.map((path) => <li key={path}>{path}</li>)}</ul>
							</div>
						)}

						{resultWarnings.length > 0 && (
							<div className="p-3 bg-warning-muted border border-warning rounded text-body">
								<p className="font-medium text-warning flex items-center gap-1.5">
									<AlertCircle size={16} /> {t("inject.warnings")}
								</p>
								<ul className="mt-1 space-y-0.5 text-caption text-warning">
									{resultWarnings.map((w) => (
										<li key={w}>{w}</li>
									))}
								</ul>
							</div>
						)}

						{lettersMissing.length > 0 && resultKind !== "empty" && (
							<p className="p-3 bg-warning-muted border border-warning rounded text-body text-warning break-words">
								{t("inject.lettersWithoutFont", {
									letters: `${lettersMissing.slice(0, 40).join(" ")}${lettersMissing.length > 40 ? " …" : ""}`,
								})}
							</p>
						)}

						{removedRedundantBackup && (
							<p className="text-body text-text-muted">{t("inject.redundantBackupRemoved")}</p>
						)}

						{resultRecording.length > 0 && (
							<div className={resultKind === "unchanged"
								? "p-3 bg-surface-muted border border-border rounded text-body text-text"
								: "p-3 bg-warning-muted border border-warning rounded text-body text-warning"}>
								<p className="font-medium">
									{t("inject.recordingIssues")}
								</p>
								<ul className="mt-1 space-y-0.5 text-caption">
									{resultRecording.map((issue) => (
										<li key={`${issue.lang}-${issue.kind}`}>
											{issue.kind === "nothing"
												? t("inject.recordingNothing", { lang: issue.lang })
												: t("inject.recordingKept", {
														lang: issue.lang,
														at: issue.detail ?? "",
												  })}
										</li>
									))}
								</ul>
							</div>
						)}

						{offerPack && (
							<div className="p-3 bg-sky-50 dark:bg-sky-950/30 border border-sky-200 dark:border-sky-800 rounded text-body text-sky-900 dark:text-sky-100">
								<p className="font-medium flex items-center gap-1.5">
									<Package size={16} /> {t("inject.recordingSaved")}
								</p>
								<p className="text-caption mt-1">
									{t("inject.recordingHint")}
								</p>

							</div>
						)}

						{result.languages_failed?.length > 0 && (
							<div className="p-3 bg-danger-muted border border-danger rounded text-body">
								<p className="font-medium text-danger">{t("inject.failedLanguages")}</p>
								{result.languages_failed.map(([lang, err]) => (
									<p key={lang} className="text-danger text-caption mt-1">
										{lang}: {localizeApiError(err)}
									</p>
								))}
							</div>
						)}

						{isRpgMaker && (
							<div className="p-3 bg-accent-muted border border-accent-fg rounded text-body space-y-2">
								<p className="font-medium text-accent-fg">
									{t("inject.registerInUi")}
								</p>
								<p id="inject-register-mode-hint" className="text-caption text-accent-fg">
									{registrationHint ?? <>
										{t("inject.registerInUiHint")}
										<code className="px-0.5">*.bak-locust</code>
										).
									</>}
								</p>
								{selectedLangs.length === 1 && (
									<div>
										<label htmlFor="inject-register-label" className="text-caption font-medium text-accent-fg">
											{t("inject.menuLabel")}
										</label>
										<input
											id="inject-register-label"
											type="text"
											value={regLabelFor(selectedLangs[0])}
											onChange={(e) => setRegLabelAndRemember(selectedLangs[0], e.target.value)}
											placeholder={defaultLabelFor(selectedLangs[0])}
											className="w-full mt-0.5 p-1.5 text-body border border-border rounded bg-surface text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
										/>
										<p className="text-caption text-accent-fg mt-0.5">
											{t("inject.menuLabelHintShort", {
												label: defaultLabelFor(selectedLangs[0]),
											})}
										</p>
									</div>
								)}

								{regReports.length > 0 && (
									<div className="text-caption text-accent-fg space-y-1">
										{regReports.map(({ lang, label, report }) => (
											<p key={lang}>
												{t("inject.regReportFull", {
													lang,
													label,
													plugins: report.plugins_js ? t("common.yes") : t("common.no"),
													maps: report.maps_patched?.length ?? 0,
													backups: report.backups?.length ?? 0,
												})}
												{report.notes?.length
													? ` — ${report.notes.slice(0, 2).join("; ")}`
													: ""}
											</p>
										))}
									</div>
								)}
							</div>
						)}

					</div>
				)}
				{capacityRecovery?.projectKey === draftProjectKey(project) && (
					<div role="status" className="mx-6 mb-4 shrink-0 rounded border border-warning bg-warning-muted p-3 text-body text-warning space-y-2">
						<p>{capacityRecovery.message}</p>
						<button
							type="button"
							onClick={reviewOversized}
							className="font-medium underline focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-fg"
						>
							{t("inject.reviewOversized" as TranslateKey)}
						</button>
					</div>
				)}
				<footer className={MODAL_FOOTER_CLASS}>
					{!result ? <>
						<button
							onClick={handleInject}
							disabled={loading || !canInject}
							className={`w-full py-2 bg-accent hover:bg-accent-hover disabled:opacity-50 disabled:cursor-not-allowed text-white rounded font-medium transition-colors ${FOCUS_RING}`}
						>
							{loading
								? <FileActivityLine fallback={t("inject.injecting")} />
								: mode === "direct"
									? t("inject.directAction")
									: mode === "replace"
										? t("inject.copyAction")
										: t("inject.injectAction")}
						</button>
						{loading && <CancelInjection />}
						{isRpgMaker && <button
							type="button"
							onClick={handleRegisterLang}
							disabled={!canRegisterLang || regLoading || selectedLangs.length === 0}
							aria-describedby={!canRegisterLang ? "inject-register-mode-hint" : undefined}
							className={`w-full py-1.5 text-body border border-accent-fg text-accent-fg hover:bg-accent-muted disabled:opacity-50 rounded font-medium ${FOCUS_RING}`}
						>
							{regLoading
								? t("inject.registering")
								: t("inject.registerOnly", {
									langs: selectedLangs.join(", ") || "lang",
								})}
						</button>}
					</> : <>
						{offerPack && onOpenPack && <button
							type="button"
							onClick={() => {
								onClose();
								onOpenPack(result?.pristine_backup_id || undefined, result?.languages_processed[0]);
							}}
							className={`mt-2 rounded text-caption font-medium text-sky-700 dark:text-sky-300 hover:underline ${FOCUS_RING}`}
						>
							{t("inject.openPack")}
						</button>}
						{isRpgMaker && <button
							type="button"
							onClick={handleRegisterLang}
							disabled={!canRegisterLang || regLoading || selectedLangs.length === 0}
							aria-describedby={!canRegisterLang ? "inject-register-mode-hint" : undefined}
							className={`w-full py-1.5 text-body bg-accent hover:bg-accent-hover disabled:opacity-50 text-white rounded font-medium ${FOCUS_RING}`}
						>
							{regLoading
								? t("inject.registering")
								: t("inject.registerUi", {
									langs: selectedLangs.join(", ") || "lang",
								})}
						</button>}
						<button
							type="button"
							onClick={() => {
								onClose();
								navigate(operationalShortcutTarget("manage-backups").path);
							}}
							className={`rounded text-caption font-medium text-accent-fg hover:underline ${FOCUS_RING}`}
						>
							{t("inject.manageBackups")}
						</button>
						<button
							onClick={onClose}
							className={`w-full py-2 bg-accent hover:bg-accent-hover text-white rounded font-medium ${FOCUS_RING}`}
						>
							{t("common.close")}
						</button>
					</>}
				</footer>
			</div>
		</div>
	);
}
