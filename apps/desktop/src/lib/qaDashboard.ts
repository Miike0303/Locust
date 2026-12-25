import type { ValidationReport, ValidationSummary } from "./api";

export const QA_PAGE_SIZE = 50;

export const qaLastRunKey = (projectKey: string) => ["validation-last-run", projectKey] as const;

export function qaIsAdvisoryKind(kind: string): boolean {
  return kind === "IdenticalToSource" || kind === "InconsistentTranslation" || kind === "NumberMismatch" || kind === "JapaneseLeft";
}

/** The report without the issues that the user ignored. */
export function openValidation(report: ValidationReport): ValidationReport {
  if (!report.ignored?.length) return report;
  const ignored = new Set(report.ignored);
  const issues = report.issues.filter((_, position) => !ignored.has(position));
  const by_kind: Record<string, number> = {};
  for (const issue of issues) {
    const kind = typeof issue.kind === "string" ? issue.kind : Object.keys(issue.kind)[0];
    by_kind[kind] = (by_kind[kind] ?? 0) + 1;
  }
  return { ...report, issues, by_kind, issues_found: issues.length, entries_with_issues: new Set(issues.map(issue => issue.entry_id)).size };
}

export function qaKindBadgeClass(kind: string): string {
  return qaIsAdvisoryKind(kind) ? "bg-warning-muted text-warning" : "bg-accent-muted text-accent-fg";
}

/** Issue rows prove prior validation, but an empty summary carries no run metadata. */
export function qaHasBeenChecked(summary: ValidationSummary, lastCheckedAt: number | null): boolean {
  return lastCheckedAt !== null || Object.values(summary).some(counts => counts.open + counts.ignored > 0);
}

export function buildQaSummary(summary: ValidationSummary, selectedKind?: string) {
  // Keep an active filter reachable even after its final issue disappears.
  const kinds = [...new Set([...Object.keys(summary), ...(selectedKind ? [selectedKind] : [])])].sort();
  return {
    open: Object.values(summary).reduce((total, counts) => total + counts.open, 0),
    kinds: kinds.map(kind => ({ kind, ...(summary[kind] ?? { open: 0, ignored: 0 }) })),
  };
}

export function qaRelativePath(filePath: string, gamePath: string): string {
  const path = filePath.replace(/\\/g, "/");
  const game = gamePath.replace(/\\/g, "/").replace(/\/+$/, "");
  const root = game + "/";
  const windows = /^[a-z]:\//i.test(root) || root.startsWith("//");
  // A project can itself be a single game file rather than a directory.
  if (windows ? path.toLowerCase() === game.toLowerCase() : path === game) return path.split("/").pop() || path;
  const inside = windows ? path.toLowerCase().startsWith(root.toLowerCase()) : path.startsWith(root);
  return inside ? path.slice(root.length) : path;
}

/** Clamp after a run or ignore action removes the last row of a later page. */
export function qaPagination(offset: number, total: number) {
  const pages = Math.max(1, Math.ceil(total / QA_PAGE_SIZE));
  const safeOffset = Math.min(offset, (pages - 1) * QA_PAGE_SIZE);
  return {
    offset: safeOffset,
    from: total === 0 ? 0 : safeOffset + 1,
    to: Math.min(safeOffset + QA_PAGE_SIZE, total),
    page: Math.floor(safeOffset / QA_PAGE_SIZE) + 1,
    pages,
  };
}
