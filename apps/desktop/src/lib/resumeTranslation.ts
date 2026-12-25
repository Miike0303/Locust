import { getActiveJobs } from "./api";
import { attachTranslationJob, subscribedTranslationJobId } from "./translationJobSession";
import { draftProjectKey } from "./projectScope";
import { readFastWorkflowReceipt } from "./fastWorkflow";
import { useEditorStore } from "../stores/editorStore";
import { useProjectStore } from "../stores/projectStore";
import { useQueueStore } from "../stores/queueStore";

/** The server goes on with a translation when the page is loaded again. Follow it,
 * so that its progress is shown, it can be cancelled and its end is reported. */
export async function resumeRunningTranslation(): Promise<void> {
  const { project } = useProjectStore.getState();
  if (!project) return;
  const { translation } = await getActiveJobs();
  const busy = subscribedTranslationJobId() !== null || useEditorStore.getState().isTranslating;
  if (!translation || busy || useProjectStore.getState().project !== project) return;
  // The queue follows its own job again, and a quick workflow does so when it is resumed.
  if (useQueueStore.getState().isRunning) return;
  const workflow = readFastWorkflowReceipt(draftProjectKey(project));
  if (workflow?.stages.some(stage => stage.result?.jobId === translation)) return;
  attachTranslationJob({ jobId: translation, projectName: project.name, providerLabel: "", resumed: true });
}
