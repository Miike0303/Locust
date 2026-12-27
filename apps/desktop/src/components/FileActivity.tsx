import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import type { ReactNode } from "react";
import { cancelFileActivity, getFileActivity, type FileActivity } from "../lib/api";
import { useT, type MessageKey, type TranslateFn } from "../lib/i18n";
import { wholePercent } from "../lib/percent";
import { addToast } from "../stores/toastStore";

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
	if (activity.cancelling) return t("fileActivity.cancelling");
	return activity.done < activity.total ? `${t(step)} ${wholePercent(activity.done, activity.total)}%` : t(step);
}

const useFileActivity = () => useQuery({
	queryKey: ["file-activity"], queryFn: getFileActivity, retry: false, gcTime: 0,
	// Each failure adds a line to the activity log.
	refetchInterval: (query) => query.state.status === "error" ? 15_000 : 1000,
});

/** The button for a running injection, until it changes the game. */
export function CancelInjection() {
	const t = useT();
	const client = useQueryClient();
	const { data, isError } = useFileActivity();
	const cancel = useMutation({
		mutationFn: cancelFileActivity,
		onSuccess: (accepted) => { if (!accepted) addToast("info", t("inject.cancelTooLate")); },
		onError: (error) => addToast("error", error.message),
		onSettled: () => client.invalidateQueries({ queryKey: ["file-activity"] }),
	});
	if (isError || !data?.can_cancel) return null;
	return (
		<button
			type="button"
			onClick={() => cancel.mutate()}
			disabled={cancel.isPending}
			className="w-full py-2 rounded border border-border text-body hover:bg-surface-muted disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-fg"
		>
			{t("inject.cancel")}
		</button>
	);
}

/** What a running injection, restore or preview of a restore is doing. Mount it only while one runs. */
export default function FileActivityLine({ fallback = null }: { fallback?: ReactNode }) {
	const t = useT();
	const { data, isError } = useFileActivity();
	return <>{(isError ? null : fileActivityText(data, t)) ?? fallback}</>;
}
