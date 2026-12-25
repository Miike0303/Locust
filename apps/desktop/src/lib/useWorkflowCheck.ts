import { skipToken, useIsMutating, useQuery } from "@tanstack/react-query";
import { getValidationSummary } from "./api";
import { projectScopedQueryFn } from "./projectScope";
import { qaLastRunKey } from "./qaDashboard";
import { workflowLastEditKey } from "./translationWrites";
import { resolveWorkflowCheckState, type WorkflowGuideCheck } from "./workflowGuide";

/** A time that this session wrote into the query cache. */
function useSessionTime(queryKey: readonly string[]): number | null {
	const { data } = useQuery<number | null>({
		queryKey,
		queryFn: skipToken,
		initialData: null,
		enabled: false,
		staleTime: Infinity,
		gcTime: Infinity,
	});
	return data ?? null;
}

/** Whether the translations of the open project were checked since the last edit. */
export function useWorkflowCheck(projectKey: string, enabled: () => boolean, validating = false): WorkflowGuideCheck {
	const summary = useQuery({
		queryKey: ["validation-summary", projectKey],
		queryFn: projectScopedQueryFn(projectKey, ({ signal }) => getValidationSummary(signal)),
		enabled,
	});
	const lastCheckedAt = useSessionTime(qaLastRunKey(projectKey));
	const latestEditAt = useSessionTime(workflowLastEditKey(projectKey));
	const running = useIsMutating({ mutationKey: ["validation-run", projectKey] });
	return resolveWorkflowCheckState({
		summary: summary.isError ? undefined : summary.data,
		lastCheckedAt,
		latestEditAt,
		isChecking: validating || running > 0,
	});
}
