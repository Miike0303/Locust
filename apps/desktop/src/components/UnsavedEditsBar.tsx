import { useEffect } from "react";
import { useT } from "../lib/i18n";
import { discardLostEdits, lostEdits, refusedEdits, saveRefusedEdits } from "../lib/unsavedEdits";
import { useDraftStore } from "../stores/draftStore";
import { useEditorStore } from "../stores/editorStore";
import { useProjectStore } from "../stores/projectStore";
import { useQueueStore } from "../stores/queueStore";

const BUTTON = "px-2 py-0.5 text-caption font-medium rounded border border-warning";

/** A translation holds the project, so edits made meanwhile wait here until it ends. */
export default function UnsavedEditsBar({ projectKey }: { projectKey: string }) {
	const t = useT();
	const translating = useEditorStore(state => state.isTranslating);
	const queueRunning = useQueueStore(state => state.isRunning);
	const running = translating || queueRunning;
	const open = useProjectStore(state => !state.projectTransitionInProgress && state.confirmedOpenProjectKey === projectKey);
	const startWorklist = useEditorStore(state => state.startValidationWorklist);
	const count = useDraftStore(state => refusedEdits(state.drafts, projectKey, running ? "auto" : "all").length);
	const canSave = useDraftStore(state => refusedEdits(state.drafts, projectKey, "save").length > 0);
	const lost = useDraftStore(state => lostEdits(state.drafts, projectKey).length);
	const older = useDraftStore(state => refusedEdits(state.drafts, projectKey, "save").length
		> refusedEdits(state.drafts, projectKey, "auto").length);
	useEffect(() => {
		if (open && !running) void saveRefusedEdits(projectKey, "auto");
	}, [open, running, projectKey]);
	if (count === 0) return null;

	return (
		<div role="status" className="flex items-center gap-3 px-4 py-1.5 border-b border-warning bg-warning-muted text-warning">
			<span className="text-caption font-medium">{t(running ? "unsaved.waiting" : "unsaved.left", { count })}
				{!running && older && ` ${t("unsaved.older")}`}
				{!running && lost > 0 && ` ${t("unsaved.lost", { count: lost })}`}
			</span>
			{!running && (
				<div className="flex items-center gap-1.5 ml-auto">
					{canSave && (
						<button type="button" onClick={() => void saveRefusedEdits(projectKey, "save")} className={BUTTON}>
							{t("unsaved.save")}
						</button>
					)}
					<button
						type="button"
						onClick={() => startWorklist(refusedEdits(useDraftStore.getState().drafts, projectKey))}
						className={BUTTON}
					>
						{t("unsaved.show")}
					</button>
					{lost > 0 && (
						<button type="button" onClick={() => discardLostEdits(projectKey)} className={BUTTON}>
							{t("unsaved.discardLost")}
						</button>
					)}
				</div>
			)}
		</div>
	);
}
