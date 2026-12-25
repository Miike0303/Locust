import { useQuery } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { getFileActivity, type FileActivity } from "../lib/api";
import { useT, type MessageKey, type TranslateFn } from "../lib/i18n";
import { wholePercent } from "../lib/percent";

const STEPS: Record<string, MessageKey> = {
	backup: "fileActivity.backup",
	copy: "fileActivity.copy",
	write: "fileActivity.write",
	check: "fileActivity.check",
	restore: "fileActivity.restore",
};

export function fileActivityText(activity: FileActivity | null | undefined, t: TranslateFn): string | null {
	const step = activity && STEPS[activity.step];
	if (!step) return null;
	return activity.done < activity.total ? `${t(step)} ${wholePercent(activity.done, activity.total)}%` : t(step);
}

/** What a running injection or restore is doing. Mount it only while one runs. */
export default function FileActivityLine({ fallback = null }: { fallback?: ReactNode }) {
	const t = useT();
	const { data, isError } = useQuery({
		queryKey: ["file-activity"], queryFn: getFileActivity, retry: false, gcTime: 0,
		// Each failure adds a line to the activity log.
		refetchInterval: (query) => query.state.status === "error" ? false : 1000,
	});
	return <>{(isError ? null : fileActivityText(data, t)) ?? fallback}</>;
}
