import { projectScopedQueryFn, useProjectScopedQueryEnabled } from "../lib/projectScope";
import { useCallback, useEffect, useState } from "react";
import { useLocation, useNavigate } from "react-router-dom";
import { useMutation, useQuery, useQueryClient } from "@tanstack/react-query";
import { ChevronLeft, ChevronRight, ShieldCheck, ShieldQuestion } from "lucide-react";
import { getValidationIssues, getValidationSummary, setValidationIssueIgnored, setValidationKindIgnored, validate, type ProjectInfo } from "../lib/api";
import { ApiError } from "../lib/apiError";
import { useLocale, useT } from "../lib/i18n";
import { buildQaSummary, qaHasBeenChecked, qaIsAdvisoryKind, qaKindBadgeClass, qaLastRunKey, qaPagination, qaRelativePath, QA_PAGE_SIZE } from "../lib/qaDashboard";
import { validationBadgeLabel, validationKindHint, validationMessage } from "../lib/validationLabels";
import { issueWalk } from "../lib/validationWorklist";
import { draftProjectKey } from "../stores/draftStore";
import { useProjectStore } from "../stores/projectStore";
import { useEditorStore } from "../stores/editorStore";
import EmptyState from "../components/EmptyState";

const FILTER_KINDS: readonly string[] = [
  "MissingPlaceholder", "ExtraPlaceholder", "EngineCode", "ExceedsCharLimit", "ExceedsBinarySlot",
  "UnencodableTranslation", "EmptyTranslation", "IdenticalToSource",
  "InconsistentTranslation", "NumberMismatch", "JapaneseLeft", "StaleTranslation", "InvalidInjectionProvenance",
];

const ACTION_BASE = "inline-flex items-center justify-center gap-1 rounded-md px-3 py-2 text-body font-medium disabled:opacity-50 focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-fg";
// Secondary actions use the neutral bordered style; the accent tint means "selected" elsewhere.
const ACTION = `${ACTION_BASE} whitespace-nowrap border border-border bg-surface text-text hover:bg-surface-muted`;
const PRIMARY_ACTION = `${ACTION_BASE} bg-accent text-white hover:bg-accent-hover`;

interface QaView { kind: string | undefined; includeIgnored: boolean; offset: number }

/** Where the user was in each project, to come back from the editor. */
export const qaViews = new Map<string, QaView>();

export default function Qa() {
  const project = useProjectStore(s => s.project);
  const projectKey = project ? draftProjectKey(project) : "";
  return <ProjectQa key={projectKey} project={project} projectKey={projectKey} />;
}

function ProjectQa({ project, projectKey }: { project: ProjectInfo | null; projectKey: string }) {
  const t = useT();
  const { locale } = useLocale();
  const navigate = useNavigate();
  const qc = useQueryClient();
  const startValidationWorklist = useEditorStore(s => s.startValidationWorklist);
  const { search } = useLocation();
  const [view, setWholeView] = useState<QaView>(() => {
    const first = { kind: undefined, includeIgnored: false, offset: 0 };
    const params = new URLSearchParams(search);
    const linkedProject = params.get("project");
    // ProjectQa remounts on project changes: an old recovery link must not
    // preselect a filter in a different database, even for the same game path.
    if (!project || (linkedProject !== null && linkedProject !== projectKey)) return first;
    const requestedKind = params.get("kind");
    const saved = qaViews.get(projectKey);
    return requestedKind && FILTER_KINDS.includes(requestedKind) && requestedKind !== saved?.kind
      ? { ...first, kind: requestedKind } : saved ?? first;
  });
  const { kind, includeIgnored, offset } = view;
  useEffect(() => { if (projectKey) qaViews.set(projectKey, view); }, [projectKey, view]);
  const setView = useCallback((change: Partial<QaView>) => setWholeView(view => ({ ...view, ...change })), []);
  const scopedEnabled = useProjectScopedQueryEnabled(projectKey);
  const issuesQuery = useQuery({
    queryKey: ["validation-issues", projectKey, kind, includeIgnored, offset],
    queryFn: projectScopedQueryFn(projectKey, ({ signal }) => getValidationIssues({ kind, include_ignored: includeIgnored, offset, limit: QA_PAGE_SIZE }, signal)),
    enabled: scopedEnabled,
    refetchOnMount: "always",
  });
  const summaryQuery = useQuery({
    queryKey: ["validation-summary", projectKey],
    queryFn: projectScopedQueryFn(projectKey, ({ signal }) => getValidationSummary(signal)),
    enabled: scopedEnabled,
    refetchOnMount: "always",
  });
  // The API has no last-run metadata. Retain only successful QA runs in this
  // QueryClient session, keyed by database as well as game path. Never persist
  // an inferred clean result across app restarts.
  const lastRunQuery = useQuery<number | null>({
    queryKey: qaLastRunKey(projectKey),
    queryFn: () => null,
    initialData: null,
    enabled: false,
    staleTime: Infinity,
    gcTime: Infinity,
  });
  const lastCheckedAt = lastRunQuery.data ?? null;
  const refresh = async () => {
    await Promise.all([
      qc.invalidateQueries({ queryKey: ["validation-issues", projectKey] }),
      qc.invalidateQueries({ queryKey: ["validation-summary", projectKey] }),
    ]);
  };
  const run = useMutation({
    mutationKey: ["validation-run", projectKey],
    mutationFn: async () => {
      // An edit that is saved during the check may not be part of it.
      const began = Date.now();
      await validate();
      return began;
    },
    onSuccess: async (began) => {
      setView({ offset: 0 });
      await refresh();
      qc.setQueryData(qaLastRunKey(projectKey), began);
    },
  });
  const ignore = useMutation({
    mutationFn: ({ issue, ignored }: { issue: number | string; ignored: boolean }) =>
      typeof issue === "number" ? setValidationIssueIgnored(issue, ignored) : setValidationKindIgnored(issue, ignored),
    onSuccess: refresh,
  });
  const data = issuesQuery.data;
  const pagination = qaPagination(offset, data?.total ?? 0);
  useEffect(() => {
    if (data && !issuesQuery.isError && offset !== pagination.offset) setView({ offset: pagination.offset });
  }, [data, offset, pagination.offset, issuesQuery.isError, setView]);

  const queries = [issuesQuery, summaryQuery];
  const noProject = !project || queries.some(q => q.error instanceof ApiError && q.error.key === "api.error.noProjectOpen");
  const failed = queries.find(q => q.isError);
  const actionError = run.error ?? ignore.error;
  const busy = run.isPending || ignore.isPending;
  const summary = buildQaSummary(summaryQuery.data ?? {}, kind);
  const chosen = summary.kinds.find(counts => counts.kind === kind);
  const ignoreKind = (ignored: boolean) => { run.reset(); ignore.mutate({ issue: kind!, ignored }); };
  const neverChecked = !qaHasBeenChecked(summaryQuery.data ?? {}, lastCheckedAt) && !data?.total;
  const checkedEmpty = lastCheckedAt !== null && summary.open === 0 && (!includeIgnored || summary.kinds.every(counts => counts.ignored === 0));
  const runValidation = () => { ignore.reset(); run.mutate(); };
  const chipClass = (active: boolean, chipKind?: string) => `rounded-full border px-3 py-1 text-body focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-accent-fg ${chipKind && qaIsAdvisoryKind(chipKind) ? `${active ? "border-warning" : "border-border"} bg-warning-muted text-warning` : active ? "border-accent-fg bg-accent-muted text-accent-fg" : "border-border bg-surface text-text-muted hover:bg-surface-muted"}`;

  return (
    <div className="flex h-full flex-col bg-surface text-text">
      <header className="space-y-4 border-b border-border px-6 py-4">
        <div className="flex flex-wrap items-center justify-between gap-3">
          <div className="flex items-center gap-2"><ShieldCheck size={20} className="text-accent-fg" /><h1 className="text-page font-bold">{t("qa.title")}</h1></div>
          <button type="button" className={`${PRIMARY_ACTION} disabled:cursor-not-allowed`} disabled={noProject || busy} onClick={runValidation}>{t(run.isPending ? "qa.running" : "qa.run")}</button>
        </div>
        {!noProject && <div className="flex flex-wrap items-center gap-2" role="group" aria-label={t("qa.filterKind")}>
          <button type="button" className={chipClass(kind === undefined)} aria-pressed={kind === undefined} onClick={() => setView({ kind: undefined, offset: 0 })}>{t("qa.all")} ({summary.open})</button>
          {summary.kinds.map(counts => <button key={counts.kind} type="button" className={chipClass(kind === counts.kind, counts.kind)} title={validationKindHint(counts.kind, t)} aria-pressed={kind === counts.kind} onClick={() => setView({ kind: counts.kind, offset: 0 })}>{validationBadgeLabel(counts.kind, t)} ({counts.open})</button>)}
          <label className="ml-2 inline-flex items-center gap-2 text-body"><input type="checkbox" className="focus:outline-none focus:ring-2 focus:ring-accent-fg" checked={includeIgnored} onChange={e => setView({ includeIgnored: e.target.checked, offset: 0 })} />{t("qa.showIgnored")}</label>
          {chosen && chosen.open > 0 ? <button type="button" className={ACTION} disabled={busy} onClick={() => ignoreKind(true)}>{t("qa.ignoreKind", { count: chosen.open })}</button>
            : chosen && chosen.ignored > 0 && <button type="button" className={ACTION} disabled={busy} onClick={() => ignoreKind(false)}>{t("qa.restoreKind", { count: chosen.ignored })}</button>}
        </div>}
      </header>
      {actionError && <div role="alert" className="px-6 py-3 text-body text-danger">{t("qa.actionError")} {actionError.message}</div>}
      <div className="flex-1 overflow-auto">
        {noProject ? <EmptyState title={t("qa.noProject.title")} description={t("qa.noProject.description")} actionLabel={t("common.goHome")} actionTo="/" />
          : failed ? <div role="alert" className="m-6 space-y-3 rounded-lg border border-border bg-surface p-4 text-center"><p className="text-danger">{t("qa.loadError")}</p><p className="text-body text-text-muted">{failed.error?.message}</p><button type="button" className={ACTION} onClick={() => { void refresh(); }}>{t("common.retry")}</button></div>
          : queries.some(q => q.isPending) ? <p role="status" className="p-6 text-body text-text-muted">{t("common.loading")}</p>
          : run.isPending ? <p role="status" className="p-6 text-body text-text-muted">{t("qa.running")}</p>
          : !data?.issues.length ? neverChecked
            ? <EmptyState icon={<ShieldQuestion size={32} aria-hidden="true" className="text-text-muted" />} title={t("qa.notChecked")} description={t("qa.notCheckedDescription")} action={<button type="button" className={PRIMARY_ACTION} disabled={busy} onClick={runValidation}>{t("qa.run")}</button>} />
            : checkedEmpty
              ? <EmptyState icon={<ShieldCheck size={32} aria-hidden="true" className="text-success" />} title={t(includeIgnored ? "qa.emptyAll" : "qa.empty")} description={t("qa.checkedAt", { time: new Date(lastCheckedAt!).toLocaleString(locale) })} />
              : <EmptyState title={t("qa.noMatchingIssues")} description={t("qa.emptyDescription")} />
          : <table className="w-full text-body">
            <thead className="sticky top-0 border-b border-border bg-surface-muted"><tr className="text-left text-caption uppercase text-text-muted">
              <th scope="col" className="px-4 py-2">{t("qa.col.kind")}</th><th scope="col" className="px-4 py-2">{t("qa.col.file")}</th><th scope="col" className="px-4 py-2">{t("qa.col.source")}</th><th scope="col" className="px-4 py-2">{t("qa.col.translation")}</th><th scope="col" className="px-4 py-2">{t("qa.col.message")}</th><th scope="col" className="px-4 py-2">{t("qa.col.actions")}</th>
            </tr></thead>
            <tbody>{data.issues.map(issue => <tr key={issue.id} className="border-b border-border hover:bg-surface-muted">
              <td className="px-4 py-2"><span className={`whitespace-nowrap rounded px-2 py-1 text-caption ${qaKindBadgeClass(issue.kind)}`} title={validationKindHint(issue.kind, t)}>{validationBadgeLabel(issue.kind, t)}</span>{issue.ignored && <span className="ml-2 text-caption text-text-muted">{t("qa.ignored")}</span>}{issue.solved && <span className="ml-2 text-caption text-success" title={t("qa.solvedHint")}>{t("qa.solved")}</span>}</td>
              <td className="max-w-48 truncate px-4 py-2" title={issue.file_path ?? undefined}>{issue.file_path ? qaRelativePath(issue.file_path, project!.path) : t("qa.unavailable")}</td>
              <td className="max-w-xs truncate px-4 py-2" title={issue.source ?? undefined}>{issue.source ?? t("qa.unavailable")}</td>
              {/* Inconsistent rows share a source; the translation is what tells them apart. */}
              {issue.source === null ? <td className="px-4 py-2 text-text-muted">{t("qa.unavailable")}</td>
                : issue.translation ? <td className="max-w-xs truncate px-4 py-2" title={issue.translation}>{issue.translation}</td>
                : <td className="px-4 py-2 italic text-text-muted">{t("qa.noTranslation")}</td>}
              <td className="px-4 py-2">{validationMessage(issue, t)}</td>
              <td className="px-4 py-2"><div className="flex flex-nowrap gap-2">
                <button type="button" className={ACTION} disabled={issue.source === null} onClick={() => { const walk = issueWalk(data.issues, issue); startValidationWorklist(walk.ids, walk.index); navigate("/editor"); }}>{t("qa.openEditor")}</button>
                <button type="button" className={ACTION} disabled={busy || issuesQuery.isFetching} onClick={() => { run.reset(); ignore.mutate({ issue: issue.id, ignored: !issue.ignored }); }}>{t(issue.ignored ? "qa.restore" : "qa.ignore")}</button>
              </div></td>
            </tr>)}</tbody>
          </table>}
      </div>
      {!noProject && !failed && data && pagination.pages > 1 && <div className="flex items-center justify-between border-t border-border bg-surface px-6 py-3">
        <span className="text-body text-text-muted">{t("qa.showing", { from: pagination.from, to: pagination.to, total: data.total })}</span>
        <div className="flex gap-2">
          <button type="button" className={ACTION} disabled={offset === 0} onClick={() => setView({ offset: Math.max(0, offset - QA_PAGE_SIZE) })}><ChevronLeft size={14} />{t("common.prev")}</button>
          <span className="px-3 py-2 text-body text-text-muted">{pagination.page} / {pagination.pages}</span>
          <button type="button" className={ACTION} disabled={offset + QA_PAGE_SIZE >= data.total} onClick={() => setView({ offset: offset + QA_PAGE_SIZE })}>{t("common.next")}<ChevronRight size={14} /></button>
        </div>
      </div>}
    </div>
  );
}
