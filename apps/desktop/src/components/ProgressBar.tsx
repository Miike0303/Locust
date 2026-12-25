import clsx from "clsx";

/** `className` sets the size of the bar and `barClassName` its color. */
export default function ProgressBar({ label, percent, className, barClassName = "bg-accent" }: {
	label: string;
	percent: number;
	className?: string;
	barClassName?: string;
}) {
	const now = Math.floor(Math.min(100, Math.max(0, percent || 0)));
	return (
		<div role="progressbar" aria-label={label} aria-valuemin={0} aria-valuemax={100} aria-valuenow={now}
			className={clsx("bg-border rounded-full overflow-hidden", className)}>
			<div className={clsx("h-full rounded-full transition-all duration-300", barClassName)} style={{ width: `${now}%` }} />
		</div>
	);
}
