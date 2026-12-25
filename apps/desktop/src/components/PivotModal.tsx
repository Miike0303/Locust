import { openProjectTransition } from "../lib/openProjectFlow";
import { IS_TAURI } from "../lib/runtime";
import { useEffect, useState } from "react";
import { useQueryClient } from "@tanstack/react-query";
import { X, GitBranch, Loader2, FolderOpen } from "lucide-react";
import { openProjectDb, runPivot, type PivotResult } from "../lib/api";
import {
	defaultPivotFileName,
	errorMessage,
	isExistingOutputError,
	pivotDatabasePath,
	pivotOpenDbArgs,
	projectInfoAfterPivotOpen,
} from "../lib/pivot";
import { dropProjectQueries } from "../lib/openProjectFlow";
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
import { useT } from "../lib/i18n";

interface PivotModalProps {
	open: boolean;
	onClose: () => void;
	/** Translated/reviewed/approved status count, not strict-pivot validation. */
	carryOverCount: number | null;
	/** Inventory total from the same statistics snapshot as carryOverCount. */
	totalEntries: number | null;
}

export default function PivotModal({
	open,
	onClose,
	carryOverCount,
	totalEntries,
}: PivotModalProps) {
	const t = useT();
	const queryClient = useQueryClient();
	const { project, setProject } = useProjectStore();
	const [loading, setLoading] = useState(false);
	const [opening, setOpening] = useState(false);
	const [error, setError] = useState<string | null>(null);
	const [result, setResult] = useState<PivotResult | null>(null);
	const { dialogRef, dialogProps, titleProps } = useModalA11y({
		open,
		ownEscape: false,
	});

	useEffect(() => {
		if (!open) return;
		setLoading(false);
		setOpening(false);
		setError(null);
		setResult(null);
	}, [open]);

	if (!open || !project) return null;

	const pickAndCreate = async () => {
		setLoading(true);
		setError(null);
		try {
			let path: string | undefined;
			const defaultName = defaultPivotFileName(project.name);
			if (IS_TAURI) {
				const { save } = await import("@tauri-apps/plugin-dialog");
				const selected = await save({
					title: t("pivot.dialog.save"),
					defaultPath: defaultName,
					filters: [
						{ name: t("pivot.filter.db"), extensions: ["db"] },
					],
				});
				if (typeof selected !== "string" || !selected) {
					setLoading(false);
					return;
				}
				path = selected;
			} else {
				const typed = prompt(t("pivot.prompt.outputPath"), defaultName);
				if (!typed) {
					setLoading(false);
					return;
				}
				path = typed;
			}

			const created = await runPivot(pivotDatabasePath(path), true);
			setResult(created);
			addLog(
				"info",
				t("activity.pivot.created", { count: created.entries, path: created.database_path }),
				undefined,
				"project",
			);
			addToast(
				"success",
				t("pivot.toast.created", {
					count: created.entries,
					path: created.database_path,
				}),
			);
		} catch (err: unknown) {
			const msg = errorMessage(err);
			const display = isExistingOutputError(msg)
				? t("pivot.toast.exists")
				: t("pivot.toast.failed", { error: msg });
			setError(display);
			addToast("error", display);
			addLog("error", t("activity.pivot.failed"), msg, "project");
		} finally {
			setLoading(false);
		}
	};

	const stayHere = () => {
		onClose();
	};

	const openCreated = async () => {
		if (!result || opening) return;
		const sourceProject = project;
		setOpening(true);
		setError(null);
		try {
			const args = pivotOpenDbArgs(result.database_path, sourceProject);
			const opened = await openProjectTransition(() => openProjectDb(
				args.databasePath,
				args.gamePath,
				args.formatId,
			));
			setProject(projectInfoAfterPivotOpen(sourceProject, opened));
			dropProjectQueries(queryClient);
			addToast("success", t("pivot.toast.opened", { path: result.database_path }));
			addLog(
				"info",
				t("activity.pivot.opened", { path: result.database_path }),
				undefined,
				"project",
			);
			onClose();
		} catch (err: unknown) {
			const msg = errorMessage(err);
			const display = t("pivot.toast.openFailed", { error: msg });
			setError(display);
			addToast("error", display);
			addLog(
				"error",
				t("activity.pivot.openFailed"),
				msg,
				"project",
			);
		} finally {
			setOpening(false);
		}
	};

	return (
		<div className={MODAL_BACKDROP_CLASS}>
			<div
				ref={dialogRef}
				{...dialogProps}
				className={modalPanelClass("max-w-md")}
			>
				<header className={`${MODAL_HEADER_CLASS} flex justify-between items-center px-6 pt-6 pb-4`}>
					<h2
						{...titleProps}
						className="text-section font-bold flex items-center gap-2"
					>
						<GitBranch size={18} />
						{t("pivot.title")}
					</h2>
					<button
						onClick={onClose}
						className="text-text-muted hover:text-text"
					>
						<X size={20} />
					</button>
				</header>

				{result ? (
					<>
						<div className={`${MODAL_BODY_CLASS} px-6 pb-4 space-y-4`}>
							<p className="text-body text-text">
								{t("pivot.success", {
									count: result.entries,
									path: result.database_path,
								})}
							</p>
							<p className="text-caption text-text-muted break-all">
								{result.database_path}
							</p>
							{error && (
								<p className="text-body text-danger">{error}</p>
							)}
						</div>
						<footer className={MODAL_FOOTER_CLASS}>
							<button
								type="button"
								onClick={stayHere}
								disabled={opening}
								className="px-3 py-2 text-body rounded border border-border bg-surface text-text hover:bg-surface-muted"
							>
								{t("pivot.stay")}
							</button>
							<button
								type="button"
								onClick={() => {
									void openCreated();
								}}
								disabled={opening}
								className="flex items-center gap-1.5 px-4 py-2 text-body font-medium rounded text-white bg-accent hover:bg-accent-hover disabled:opacity-50"
							>
								{opening ? (
									<Loader2 size={16} className="animate-spin" />
								) : (
									<FolderOpen size={16} />
								)}
								{t("pivot.openNow")}
							</button>
						</footer>
					</>
				) : (
					<>
						<div className={`${MODAL_BODY_CLASS} px-6 pb-4 space-y-4`}>
							<p className="text-body text-text">
								{t("pivot.explain")}
							</p>
							<p className="text-body text-text-muted">
								{t("pivot.skipNote")}
							</p>
							{carryOverCount !== null && totalEntries !== null && (
								<p className="text-body font-medium">
									{t("pivot.statusCount", {
										count: carryOverCount,
										total: totalEntries,
									})}
								</p>
							)}
							{error && (
								<p className="text-body text-danger">{error}</p>
							)}
						</div>
						<footer className={MODAL_FOOTER_CLASS}>
							<button
								type="button"
								onClick={onClose}
								className="px-3 py-2 text-body rounded border border-border bg-surface text-text hover:bg-surface-muted"
							>
								{t("common.cancel")}
							</button>
							<button
								type="button"
								onClick={() => {
									void pickAndCreate();
								}}
								disabled={loading}
								className="flex items-center gap-1.5 px-4 py-2 text-body font-medium rounded text-white bg-accent hover:bg-accent-hover disabled:opacity-50"
							>
								{loading ? (
									<Loader2 size={16} className="animate-spin" />
								) : (
									<GitBranch size={16} />
								)}
								{loading ? t("pivot.creating") : t("pivot.create")}
							</button>
						</footer>
					</>
				)}
			</div>
		</div>
	);
}
