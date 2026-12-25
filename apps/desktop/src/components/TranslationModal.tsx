import { useTranslationSettings } from "../lib/useTranslationSettings";
import { useTranslationEstimate } from "../lib/useTranslationEstimate";
import TranslationEstimate from "./TranslationEstimate";
import { localizeApiError, normalizeProviderHealth } from "../lib/apiError";
import { formatObservedCost } from "../lib/translationCost";
import { useState, useEffect, useRef } from "react";
import { X } from "lucide-react";
import { useQuery } from "@tanstack/react-query";
import { useNavigate } from "react-router-dom";
import * as api from "../lib/api";
import type { TranslationStartParams } from "../lib/api";
import { subscribeToJob } from "../lib/ws";
import { draftProjectKey } from "../lib/projectScope";
import { translationModalStep } from "../lib/translationJob";
import { startSingleTranslation } from "../lib/translationStart";
import {
	clearTranslationSnapshotIfIdle,
	reconnectTranslationJob,
	requestTranslationCancel,
	setTranslationModalOpen,
} from "../lib/translationJobSession";
import {
	detectSourceLanguage,
	resolveTranslationDefaults,
	coerceProviderId,
	readLastUsedTranslationPrefs,
	readProjectLanguages,
	saveLastUsedTranslationPrefs,
	saveProjectLanguages,
	readTranslationFallbacks,
	saveTranslationFallbacks,
	buildTranslationStartParams,
} from "../lib/translationDefaults";
import { languageOptions } from "../lib/languages";
import { useEditorStore } from "../stores/editorStore";
import { useProjectStore } from "../stores/projectStore";
import { addLog } from "../stores/logStore";
import { addToast } from "../stores/toastStore";
import {
	useModalA11y,
	MODAL_BACKDROP_CLASS,
	modalPanelClass,
} from "../lib/modalA11y";
import {
	operationalShortcutTarget,
	type OperationalShortcut,
} from "../lib/settingsNav";
import { formatProviderOptionLabel } from "../lib/providerReadiness";
import { useLocale, useT } from "../lib/i18n";

interface TranslationModalProps {
	open: boolean;
	onClose: () => void;
	totalPending: number;
	onComplete: () => void;
	onReview?: () => void;
	/** Source strings of the open project, used to guess its language. */
	sampleSources?: readonly string[];
	/** Optional multiple selection; otherwise use the editor's current row. */
	selectedIds?: readonly string[];
}

export default function TranslationModal({
	open,
	onClose,
	totalPending,
	onComplete,
	onReview,
	sampleSources,
	selectedIds,
}: TranslationModalProps) {
	const t = useT();
	const { locale } = useLocale();
	const navigate = useNavigate();
	const { data: providers } = useQuery({
		queryKey: ["providers"],
		queryFn: api.getProviders,
		enabled: open,
	});
	const {
		data: config,
		isFetched: configFetched,
		isError: configError,
	} = useQuery({
		queryKey: ["config"],
		queryFn: api.getConfig,
		enabled: open,
	});
	const { isTranslating, jobSnapshot, selectedEntryId } = useEditorStore();
	const selectedRows = selectedIds ?? (selectedEntryId ? [selectedEntryId] : []);
	const { project } = useProjectStore.getState();
	const projectKey = project ? draftProjectKey(project) : "";
	const { dialogRef, dialogProps, titleProps } = useModalA11y({
		open,
		ownEscape: false,
	});

	const [providerId, setProviderId] = useState("");
	const [sourceLang, setSourceLang] = useState("auto");
	const [targetLang, setTargetLang] = useState("es");
	const [batchSize, setBatchSize] = useState<number | undefined>(undefined);
	const [maxConcurrent, setMaxConcurrent] = useState<number | undefined>(undefined);
	const [costLimit, setCostLimit] = useState("");
	const [gameContext, setGameContext] = useState("");
	const [useGlossary, setUseGlossary] = useState(true);
	const [useMemory, setUseMemory] = useState(true);
	const [dialogueContext, setDialogueContext] = useState(true);
	const [scope, setScope] = useState<"all" | "selected" | "files">("all");
	const [scopeFiles, setScopeFiles] = useState<string[]>([]);
	const [priorityFiles, setPriorityFiles] = useState("");
	const { data: files } = useQuery({
		queryKey: ["file-stats", projectKey],
		queryFn: () => api.getFileStats(),
		enabled: open && !!project && scope === "files",
	});
	const [failedIds, setFailedIds] = useState<string[]>([]);
	const lastStart = useRef<{ params: TranslationStartParams; projectKey: string } | null>(null);
	const receiptSubscription = useRef<(() => void) | null>(null);
	const receiptGeneration = useRef(0);
	useEffect(() => {
		setScope("all");
		setScopeFiles([]);
		setPriorityFiles("");
		setGameContext("");
		setFailedIds([]);
		lastStart.current = null;
		receiptGeneration.current++;
		receiptSubscription.current?.();
	}, [projectKey]);
	useEffect(() => () => receiptSubscription.current?.(), []);

	// Progress state
	const [testingHealth, setTestingHealth] = useState(false);
	const [healthResult, setHealthResult] = useState<{
		ok: boolean;
		message: string;
	} | null>(null);

	const [startError, setStartError] = useState<string | null>(null);

	// Apply resolved defaults (last-used > Settings config > fallbacks) once per open,
	// as soon as the config query settles (success or error — dead backend keeps fallbacks).
	const defaultsAppliedRef = useRef(false);
	useEffect(() => {
		if (!open) {
			defaultsAppliedRef.current = false;
			return;
		}
		if (defaultsAppliedRef.current || !(configFetched || configError)) return;
		defaultsAppliedRef.current = true;
		const d = resolveTranslationDefaults(
			config,
			readLastUsedTranslationPrefs(),
			{
				detectedSource: detectSourceLanguage(sampleSources ?? []),
				uiLocale: locale,
				own: readProjectLanguages(projectKey),
			},
		);
		setProviderId(coerceProviderId(d.providerId, providers, config));
		setSourceLang(d.sourceLang);
		setTargetLang(d.targetLang);
		setBatchSize(d.batchSize);
		setMaxConcurrent(d.maxConcurrent);
		setCostLimit(d.costLimit);
		setFallbackIds(readTranslationFallbacks());
	}, [open, config, configFetched, configError, providers, sampleSources, locale, projectKey]);

	const {
		fallbackIds, setFallbackIds, fallbackPick, setFallbackPick,
		addFallback, removeFallback, providerReadiness,
	} = useTranslationSettings({
		providerId, setProviderId, providers, config,
	});

	useEffect(() => {
		setHealthResult(null);
	}, [providerId]);

	useEffect(() => {
		setTranslationModalOpen(open);
		if (!open) {
			clearTranslationSnapshotIfIdle();
		} else {
			setStartError(null);
		}
	}, [open]);
	useEffect(
		() => () => {
			setTranslationModalOpen(false);
		},
		[],
	);

	const buildParams = () => {
		const base = buildTranslationStartParams({
			providerId, fallbackIds, sourceLang, targetLang, batchSize,
			maxConcurrent, costLimit, gameContext,
			filePaths: scope === "files" ? scopeFiles : undefined,
			entryIds: scope === "selected" ? selectedRows : undefined,
			filePriority: priorityFiles.split(/\r?\n/).filter(path => path.length > 0),
		});
		// Omitted keeps the backend default; only an explicit opt-out is sent.
		const context = dialogueContext ? {} : { dialogue_window: 0 };
		return { ...base, options: { ...base.options, use_glossary: useGlossary, use_memory: useMemory, ...context } };
	};
	const step = translationModalStep({ isTranslating, snapshot: jobSnapshot });
	const estimate = useTranslationEstimate({ enabled: open && step === "configure", config, buildParams });

	const scopeEmpty = (scope === "selected" && selectedRows.length === 0) || (scope === "files" && scopeFiles.length === 0);
	const handleStart = async (retryParams?: TranslationStartParams) => {
		if (estimate.pending) return;
		if (!retryParams && scopeEmpty) return;
		const currentProject = useProjectStore.getState().project;
		if (!currentProject || draftProjectKey(currentProject) !== projectKey) return;
		// Persist last-used selection for next time
		saveLastUsedTranslationPrefs({
			provider: providerId,
			source: sourceLang,
			target: targetLang,
			batchSize,
			maxConcurrent,
			costLimit,
		});
		saveTranslationFallbacks(fallbackIds);
		const used = retryParams?.options ?? { source_lang: sourceLang, target_lang: targetLang };
		saveProjectLanguages(projectKey, { source: used.source_lang, target: used.target_lang });
		const chainLabel = [providerId, ...fallbackIds].join(" → ");
		addLog(
			"info",
			batchSize === undefined
				? t("activity.translation.startingDefault", { chain: chainLabel, source: sourceLang, target: targetLang })
				: t("activity.translation.starting", { chain: chainLabel, source: sourceLang, target: targetLang, count: batchSize }),
			undefined,
			"translation",
		);
		try {
			const params = retryParams ?? buildParams();
			const projectName =
				useProjectStore.getState().project?.name ?? "Project";
			const providerLabel =
				providers?.find((p) => p.id === providerId)?.name ?? providerId;
			const result = await startSingleTranslation(params, { projectName, providerLabel });
			if (!result) return;
			const ownerProject = useProjectStore.getState().project;
			if (!ownerProject || draftProjectKey(ownerProject) !== projectKey) return;
			lastStart.current = { params, projectKey };
			setFailedIds([]);
			receiptSubscription.current?.();
			const generation = ++receiptGeneration.current;
			const finishReceipt = (ids: readonly string[] = []) => {
				if (receiptGeneration.current !== generation) return;
				setFailedIds([...ids]);
				receiptSubscription.current?.();
				receiptSubscription.current = null;
			};
			// This observer survives closing the modal. The job session
			// continues to own progress and cancellation.
			receiptSubscription.current = subscribeToJob(result.job_id, {
				onCompleted: event => finishReceipt(event.failed_ids),
				onFailed: event => finishReceipt(event.error === "cancelled" ? [] : event.failed_ids),
				onPaused: () => finishReceipt(),
			}, "translate", projectKey);
			addLog(
				"info",
				t("activity.translation.started", { chain: chainLabel }),
				undefined,
				"translation",
			);
		} catch (err: any) {
			addLog(
				"error",
				t("activity.translation.startFailed", { error: String(err.message ?? err) }),
				err.stack ?? String(err),
				"translation",
			);
			addToast("error", t("translate.toast.startFailed", { error: localizeApiError(err.message ?? String(err)) }));
			setStartError(localizeApiError(err.message ?? String(err)));
		}
	};
	const handleRetryFailed = () => {
		const previous = lastStart.current;
		if (!previous || previous.projectKey !== projectKey || failedIds.length === 0) return;
		void handleStart({
			...previous.params,
			options: { ...previous.params.options, file_paths: undefined, entry_ids: [...failedIds] },
		});
	};

	const handleCancel = async () => {
		if (jobSnapshot?.cancelling) return;
		await requestTranslationCancel();
	};

	const handleClose = () => {
		onClose();
		if (jobSnapshot?.done || jobSnapshot?.error) onComplete();
	};

	const openSettings = (shortcut: OperationalShortcut) => {
		handleClose();
		navigate(operationalShortcutTarget(shortcut).path);
	};


	const handleTestConnection = async () => {
		if (!providerId || testingHealth) return;
		setTestingHealth(true);
		setHealthResult(null);
		try {
			const result = await api.checkProviderHealth(providerId);
			setHealthResult(result);
		} catch (err: unknown) {
			const raw = err instanceof Error ? err.message : String(err);
			const result = normalizeProviderHealth({ ok: false, message: raw });
			addLog("warning", result.message, result.rawMessage, "provider-health");
			setHealthResult(result);
		} finally {
			setTestingHealth(false);
		}
	};

	const handleReview = () => {
		onClose();
		onComplete();
		onReview?.();
	};

	if (!open) return null;

	const done = jobSnapshot?.done ?? false;
	const batchFailures = jobSnapshot?.batchFailures;
	const completedWithErrors = done && (batchFailures?.count ?? 0) > 0;
	const cancelled = jobSnapshot?.cancelled ?? false;
	const cancelling = jobSnapshot?.cancelling ?? false;
	const disconnected = jobSnapshot?.disconnected ?? false;
	const error = jobSnapshot?.error ?? null;
	const outcomeUnknown = jobSnapshot?.outcomeUnknown ?? false;
	const completed = jobSnapshot?.completed ?? 0;
	const total = jobSnapshot?.total ?? 0;
	const costSoFar = jobSnapshot?.costSoFar ?? 0;
	const lastTranslated = jobSnapshot?.lastTranslated ?? "";
	const activeProviderLabel = jobSnapshot?.activeProviderLabel ?? "";
	const progressPercent = total > 0 ? (completed / total) * 100 : 0;

	return (
		<div className={MODAL_BACKDROP_CLASS}>
			<div
				ref={dialogRef}
				{...dialogProps}
				className={modalPanelClass("max-w-lg max-h-[calc(100vh-2rem)] flex flex-col my-4")}
			>
				<header className="flex justify-between items-center shrink-0 p-6 border-b border-border">
					<h2 {...titleProps} className="text-section font-bold">
						{step === "configure"
							? t("translate.title")
							: t("translate.progressTitle")}
					</h2>
					<button
						onClick={handleClose}
						aria-label={t("translate.closeAria")}
						className="text-text-muted hover:text-text"
					>
						<X aria-hidden="true" size={20} />
					</button>
				</header>

				<div className="flex-1 min-h-0 overflow-y-auto p-6">
					{step === "configure" && (
						<div className="space-y-4">
							<fieldset className="space-y-2">
								<legend className="text-body font-medium">{t("translate.scope")}</legend>
								<label className="flex items-center gap-2 text-body">
									<input type="radio" name="translation-scope" checked={scope === "all"} onChange={() => setScope("all")} />
									{t("translate.scope.all")}
								</label>
								{selectedRows.length > 0 && (
									<label className="flex items-center gap-2 text-body">
										<input type="radio" name="translation-scope" checked={scope === "selected"} onChange={() => setScope("selected")} />
										{t("translate.scope.selected")}
									</label>
								)}
								<label className="flex items-center gap-2 text-body">
									<input type="radio" name="translation-scope" checked={scope === "files"} onChange={() => setScope("files")} />
									{t("translate.scope.files")}
								</label>
								{scope === "files" && (
									<>
										<label htmlFor="translation-scope-files" className="text-caption">{t("translate.scope.files")}</label>
										<select
											id="translation-scope-files" multiple size={4} value={scopeFiles}
											onChange={e => setScopeFiles(Array.from(e.target.selectedOptions, option => option.value))}
											className="w-full p-2 border border-border rounded bg-surface text-body"
										>
											{files?.map(file => <option key={file.file_path} value={file.file_path}>{file.file_path}</option>)}
										</select>
									</>
								)}
								<p className="text-caption text-text-muted">{t("translate.scope.hint")}</p>
								<label htmlFor="translation-priority" className="block text-body font-medium">{t("translate.priority")}</label>
								<textarea id="translation-priority" value={priorityFiles} onChange={e => setPriorityFiles(e.target.value)} rows={2} className="w-full p-2 border border-border rounded bg-surface text-body" />
								<p className="text-caption text-text-muted">{t("translate.priorityHint")}</p>
							</fieldset>
							<div>
								<div className="flex items-end justify-between gap-2">
									<label htmlFor="translation-provider" className="text-body font-medium">{t("translate.provider")}</label>
									<button
										type="button"
										onClick={handleTestConnection}
										disabled={!providerId || testingHealth}
										className="text-caption font-medium text-accent-fg hover:underline disabled:opacity-50 disabled:cursor-not-allowed"
									>
										{testingHealth ? t("translate.testing") : t("translate.testConnection")}
									</button>
								</div>
								<select id="translation-provider"
									value={providerId}
									onChange={(e) => {
										setProviderId(e.target.value);
										setFallbackIds((prev) =>
											prev.filter((id) => id !== e.target.value),
										);
									}}
									className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
								>
									{providers?.map((p) => (
										<option key={p.id} value={p.id}>
											{formatProviderOptionLabel(p)}
										</option>
									))}
								</select>
								{!providerReadiness.ready &&
									providerReadiness.reason === "missing_key" && (
										<div className="mt-2 p-2 rounded border border-warning bg-warning-muted text-body text-warning">
											{t("translate.needsKey")}{" "}
											<button
												type="button"
												onClick={() => openSettings("provider-settings")}
												className="font-medium text-accent-fg hover:underline"
											>
												{t("translate.openSettings")}
											</button>
										</div>
									)}
								{healthResult && (
									<div
										className={`mt-2 p-2 rounded border text-body ${
											healthResult.ok
												? "border-success bg-success-muted text-success"
												: "border-danger bg-danger-muted text-danger"
										}`}
									>
										{healthResult.message}
									</div>
								)}
								<button
									type="button"
									onClick={() => openSettings("provider-settings")}
									className="mt-1 text-caption font-medium text-accent-fg hover:underline"
								>
									{t("translate.providerSettings")}
								</button>
							</div>
							<div>
								<label htmlFor="translation-fallbacks" className="text-body font-medium">{t("translate.fallbacks")}
								</label>
								<p className="text-caption text-text-muted mt-0.5 mb-1">
									{t("translate.fallbacksHint")}
								</p>
								<div className="flex gap-2">
									<select id="translation-fallbacks"
										value={fallbackPick}
										onChange={(e) => setFallbackPick(e.target.value)}
										className="flex-1 p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
									>
										<option value="">{t("translate.addFallback")}</option>
										{providers
											?.filter(
												(p) => p.id !== providerId && !fallbackIds.includes(p.id),
											)
											.map((p) => (
												<option key={p.id} value={p.id}>
													{formatProviderOptionLabel(p)}
												</option>
											))}
									</select>
									<button
										type="button"
										onClick={addFallback}
										disabled={!fallbackPick}
										className="px-3 py-2 bg-surface-muted text-text hover:bg-surface rounded text-body font-medium disabled:opacity-50"
									>
										{t("common.add")}
									</button>
								</div>
								{fallbackIds.length > 0 && (
									<ol className="mt-2 space-y-1">
										{fallbackIds.map((id, i) => {
											const name =
												providers?.find((p) => p.id === id)?.name ?? id;
											return (
												<li
													key={id}
													className="flex items-center justify-between text-body px-2 py-1 bg-surface-muted rounded"
												>
													<span>
														<span className="text-text-muted mr-2">{i + 1}.</span>
														{name}
													</span>
													<button
														type="button"
														onClick={() => removeFallback(id)}
														className="text-danger hover:underline text-caption font-medium"
													>
														{t("common.remove")}
													</button>
												</li>
											);
										})}
									</ol>
								)}
							</div>
							<div className="grid grid-cols-2 gap-3">
								<div>
									<label htmlFor="translation-source" className="text-body font-medium">{t("translate.source")}</label>
									<select id="translation-source"
										value={sourceLang}
										onChange={(e) => setSourceLang(e.target.value)}
										className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
									>
										<option value="auto">{t("translate.autoDetect")}</option>
										{languageOptions(sourceLang).map((l) => (
											<option key={l.code} value={l.code}>
												{l.label}
											</option>
										))}
									</select>
								</div>
								<div>
									<label htmlFor="translation-target" className="text-body font-medium">{t("translate.target")}</label>
									<select id="translation-target"
										value={targetLang}
										onChange={(e) => setTargetLang(e.target.value)}
										className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
									>
										{languageOptions(targetLang).map((l) => (
											<option key={l.code} value={l.code}>
												{l.label}
											</option>
										))}
									</select>
								</div>
							</div>
							<div>
								<label htmlFor="translation-gameContext" className="text-body font-medium">{t("translate.gameContext")}</label>
								<textarea id="translation-gameContext"
									value={gameContext}
									onChange={(e) => setGameContext(e.target.value)}
									rows={2}
									placeholder={t("translate.gameContextPlaceholder")}
									className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
								/>
							</div>
							<div className="flex items-center gap-4">
								<label className="flex items-center gap-2 text-body">
									<input
										type="checkbox"
										checked={useGlossary}
										onChange={(e) => setUseGlossary(e.target.checked)}
									/>{" "}
									{t("translate.useGlossary")}
								</label>
								<button
									type="button"
									onClick={() => openSettings("manage-glossary")}
									className="text-caption font-medium text-accent-fg hover:underline"
								>
									{t("translate.manageGlossary")}
								</button>
								<label className="flex items-center gap-2 text-body">
									<input
										type="checkbox"
										checked={useMemory}
										onChange={(e) => setUseMemory(e.target.checked)}
									/>{" "}
									{t("translate.useMemory")}
								</label>
								<label className="flex items-center gap-2 text-body" title={t("translate.dialogueContextHint")}>
									<input
										type="checkbox"
										checked={dialogueContext}
										onChange={(e) => setDialogueContext(e.target.checked)}
									/>{" "}
									{t("translate.dialogueContext")}
								</label>
							</div>
	                        {(providerId === "grok" || providerId === "grok-sub") && (
	                            <button type="button" className="text-body text-accent-fg underline"
	                                onClick={() => { setBatchSize(10); setMaxConcurrent(10); }}>
	                                {t("translate.grokThroughputPreset")}
	                            </button>
	                        )}
							<div className="grid grid-cols-3 gap-3">
								<div>
									<label htmlFor="translation-batchSize" className="text-body font-medium">{t("translate.batchSize")}</label>
									<input id="translation-batchSize"
										type="number"
										value={batchSize ?? ""}
										placeholder={t("common.providerDefault")}
										onChange={(e) => setBatchSize(e.target.value ? +e.target.value : undefined)}
										min={1}
										className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
									/>
								</div>
								<div>
									<label htmlFor="translation-parallelRequests"
										className="text-body font-medium"
										title={t("translate.parallelTitle")}
									>{t("translate.parallelRequests")}
									</label>
									<select id="translation-parallelRequests"
										value={maxConcurrent ?? ""}
										onChange={(e) => setMaxConcurrent(e.target.value ? +e.target.value : undefined)}
										className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
									>
										<option value="">{t("common.providerDefault")}</option>
										{Array.from({ length: 10 }, (_, i) => i + 1).map((n) => (
											<option key={n} value={n}>
												{n}
											</option>
										))}
									</select>
								</div>
								<div>
									<label htmlFor="translation-costLimit" className="text-body font-medium">{t("translate.costLimit")}</label>
									<input id="translation-costLimit"
										value={costLimit}
										onChange={(e) => setCostLimit(e.target.value)}
										placeholder={t("translate.noLimit")}
										className="mt-1 w-full p-2 border border-border rounded bg-surface text-body text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg focus:border-accent-fg"
									/>
								</div>
							</div>
							<p className="text-body text-text-muted">
								{t("translate.pending", { count: totalPending })}
							</p>
							{startError && (
								<div className="p-2 bg-danger-muted border border-danger rounded text-body text-danger">
									{startError}
								</div>
							)}
							<TranslationEstimate estimate={estimate} />
						</div>
					)}

					{step === "progress" && (
						<div className="space-y-4">
							<div className="w-full bg-border rounded-full h-3">
								<div
									className={`h-3 rounded-full transition-all ${outcomeUnknown || completedWithErrors ? "bg-warning" : error ? "bg-danger" : "bg-accent"}`}
									style={{ width: `${progressPercent}%` }}
								/>
							</div>
							<div className={`text-center text-body ${outcomeUnknown || completedWithErrors ? "text-warning" : error ? "text-danger" : ""}`}>
								{error
									? t(outcomeUnknown ? "translate.outcomeUnknown" : "translate.failed")
									: completedWithErrors
										? t("translate.completedWithErrors")
										: done
											? t("translate.complete")
											: cancelled
												? t("translate.cancelled")
												: `${completed} / ${total}`}
								{` · ${formatObservedCost(costSoFar, jobSnapshot?.costIsComplete, t)}`}
							</div>
							{activeProviderLabel && !done && !cancelled && !error && (
								<div className="text-caption text-center text-accent-fg">
									{t("translate.usingProvider", { name: activeProviderLabel })}
								</div>
							)}
							{lastTranslated && !done && !cancelled && !error && (
								<div className="text-caption text-text-muted truncate">
									{t("translate.last", { text: lastTranslated })}
								</div>
							)}
							{disconnected && (
								<div role="status" className="p-2 bg-warning-muted border border-warning rounded text-body text-warning space-y-2">
									<p>{t("translate.connectionLost")}</p>
									<p>{t("translate.connectionLostHint")}</p>
									<button
										onClick={reconnectTranslationJob}
										className="w-full py-2 bg-accent hover:bg-accent-hover text-white rounded font-medium"
									>
										{t("translate.reconnect")}
									</button>
								</div>
							)}
							{error && (
								<div className={`p-2 border rounded text-body ${outcomeUnknown ? "bg-warning-muted border-warning text-warning" : "bg-danger-muted border-danger text-danger"}`}>
									{error}
								</div>
							)}
							{completedWithErrors && batchFailures && (
								<div role="status" className="p-2 bg-warning-muted border border-warning rounded text-body text-warning space-y-1">
									<p>{t("translate.completedWithErrorsSummary", { translated: completed, count: batchFailures.count })}</p>
									<p className="whitespace-pre-wrap break-words">{batchFailures.lastReason}</p>
									<p>{t("translate.pendingRetryHint")}</p>
								</div>
							)}
						</div>
					)}
				</div>

				<footer className="shrink-0 border-t border-border bg-surface p-6 rounded-b-lg">
					{!isTranslating && failedIds.length > 0 && lastStart.current?.projectKey === projectKey && (
						<button type="button" onClick={handleRetryFailed} className="w-full mb-2 py-2 bg-accent hover:bg-accent-hover text-white rounded font-medium">
							{t("translate.retryFailed", { count: failedIds.length })}
						</button>
					)}
					{step === "configure" && (
						<button
							onClick={() => void handleStart()}
							disabled={estimate.pending || scopeEmpty}
							className="w-full py-2 bg-accent hover:bg-accent-hover disabled:opacity-50 disabled:cursor-not-allowed text-white rounded font-medium transition-colors"
						>
							{t("translate.start")}
						</button>
					)}
					{step === "progress" && (
						<>
							{!done && !cancelled && !error && (
								<button
									onClick={handleCancel}
									disabled={cancelling}
									className="w-full py-2 bg-red-600 hover:bg-red-700 disabled:opacity-50 disabled:cursor-not-allowed text-white rounded font-medium transition-colors"
								>
									{cancelling ? t("translate.cancelling") : t("translate.cancel")}
								</button>
							)}
							{(done || cancelled || error) && (
								<div className="flex gap-2">
									<button
										onClick={handleClose}
										className={`w-full py-2 rounded font-medium ${
											done && onReview
												? "bg-surface-muted text-text hover:bg-surface"
												: "bg-accent hover:bg-accent-hover text-white"
										}`}
									>
										{t("common.close")}
									</button>
									{done && onReview && (
										<button
											onClick={handleReview}
											className="w-full py-2 bg-accent hover:bg-accent-hover text-white rounded font-medium"
										>
											{t("translate.review")}
										</button>
									)}
								</div>
							)}
						</>
					)}
				</footer>
			</div>
		</div>
	);
}
