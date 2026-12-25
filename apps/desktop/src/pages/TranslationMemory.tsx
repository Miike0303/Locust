import { useState, useCallback, useEffect } from "react";
import { useQuery, useQueryClient } from "@tanstack/react-query";
import { Search, Trash2, Database, ChevronLeft, ChevronRight } from "lucide-react";
import { getTranslationMemory, getTranslationMemoryStats, getTranslationMemoryLangPairs, deleteTranslationMemoryEntry, clearTranslationMemory } from "../lib/api";
import ConfirmDialog from "../components/ConfirmDialog";
import EmptyState from "../components/EmptyState";
import { addToast } from "../stores/toastStore";
import { useProjectStore } from "../stores/projectStore";
import { ApiError } from "../lib/apiError";
import { formatDateTime } from "../lib/dates";
import { useLocale, useT } from "../lib/i18n";

import { memoryPageOffset, MEMORY_PAGE_SIZE as PAGE_SIZE } from "../lib/memoryPagination";

function errorMessage(err: unknown, fallback: string): string {
  return err instanceof Error ? err.message : fallback;
}

export default function TranslationMemory() {
  const project = useProjectStore((s) => s.project);
  const projectScope = project?.database_path ?? project?.path ?? null;
  // Reset filters, pagination and pending confirmations when the project changes.
  return <ProjectTranslationMemory key={projectScope} projectScope={projectScope} />;
}

function ProjectTranslationMemory({ projectScope }: { projectScope: string | null }) {
  const t = useT();
  const { locale } = useLocale();
  const qc = useQueryClient();
  const [search, setSearch] = useState("");
  const [langPair, setLangPair] = useState<string | undefined>();
  const [offset, setOffset] = useState(0);
  const [searchInput, setSearchInput] = useState("");

  const statsQuery = useQuery({
    queryKey: ["tm-stats", projectScope],
    queryFn: ({ signal }) => getTranslationMemoryStats(signal),
    enabled: projectScope !== null,
    refetchOnMount: "always",
  });

  const langPairsQuery = useQuery({
    queryKey: ["tm-lang-pairs", projectScope],
    queryFn: ({ signal }) => getTranslationMemoryLangPairs(signal),
    enabled: projectScope !== null,
    refetchOnMount: "always",
  });

  const entriesQuery = useQuery({
    queryKey: ["tm-entries", projectScope, search, langPair, offset],
    queryFn: ({ signal }) => getTranslationMemory({ search: search || undefined, lang_pair: langPair, limit: PAGE_SIZE, offset }, signal),
    enabled: projectScope !== null,
    staleTime: 10_000,
    refetchOnMount: "always",
  });

  const queries = [entriesQuery, statsQuery, langPairsQuery];
  const failed = queries.find((query) => query.isError);
  const isError = failed !== undefined;
  const error = failed?.error;
  const isLoading = queries.some((query) => query.isPending);
  const { data } = entriesQuery;
  const { data: stats } = statsQuery;
  const { data: langPairs } = langPairsQuery;
  const retry = () => Promise.all(queries.map((query) => query.refetch()));

  // Deleting the final row of a later page must not strand the user on an
  // empty offset with no pagination controls. Keep valid pages unchanged.
  useEffect(() => {
    if (data && !isError) {
      setOffset((current) => memoryPageOffset(current, data.total));
    }
  }, [data, isError]);

  const entries = data?.entries ?? [];
  const total = data?.total ?? 0;
  const totalPages = Math.ceil(total / PAGE_SIZE);
  const currentPage = Math.floor(offset / PAGE_SIZE) + 1;
  const hasActiveFilter = Boolean(search || langPair);

  const handleSearch = useCallback(() => {
    setSearch(searchInput);
    setOffset(0);
  }, [searchInput]);

  const handleClearSearch = useCallback(() => {
    setSearchInput("");
    setSearch("");
    setLangPair(undefined);
    setOffset(0);
  }, []);

  const [entryToDelete, setEntryToDelete] = useState<{ hash: string; lp: string } | null>(null);
  const [confirmClearAll, setConfirmClearAll] = useState(false);

  const invalidateMemory = () => {
    // Invalidate only this project; an old mutation may finish after a switch.
    for (const key of ["tm-entries", "tm-stats", "tm-lang-pairs"]) {
      void qc.invalidateQueries({ queryKey: [key, projectScope] });
    }
  };

  const handleDeleteConfirmed = async () => {
    if (!entryToDelete) return;
    const { hash, lp } = entryToDelete;
    setEntryToDelete(null);
    try {
      await deleteTranslationMemoryEntry(hash, lp);
      addToast("success", t("memory.toast.deleted"));
      invalidateMemory();
    } catch (err) {
      addToast("error", t("memory.toast.deleteFailed", { error: errorMessage(err, t("common.tryAgain")) }));
    }
  };

  const handleClearAllConfirmed = async () => {
    setConfirmClearAll(false);
    try {
      await clearTranslationMemory();
      addToast("success", t("memory.toast.cleared"));
      setOffset(0);
      invalidateMemory();
    } catch (err) {
      addToast("error", t("memory.toast.clearFailed", { error: errorMessage(err, t("common.tryAgain")) }));
    }
  };

  if (projectScope === null || queries.some((query) => query.error instanceof ApiError && query.error.key === "api.error.noProjectOpen")) {
    return (
      <div className="flex flex-col h-full bg-surface text-text">
        <h1 className="px-6 py-4 border-b border-border text-page font-bold">{t("memory.title")}</h1>
        <EmptyState title={t("memory.noProject.title")} description={t("memory.noProject.description")} actionLabel={t("common.goHome")} actionTo="/" />
      </div>
    );
  }

  return (
    <div className="flex flex-col h-full bg-surface text-text">
      {/* Header */}
      <div className="px-6 py-4 border-b border-border bg-surface">
        <div className="flex items-center justify-between mb-3">
          <div className="flex items-center gap-3">
            <Database size={20} className="text-accent-fg" />
            <h1 className="text-page font-bold">{t("memory.title")}</h1>
          </div>
          <button
            onClick={() => setConfirmClearAll(true)}
            className="flex items-center gap-1.5 px-3 py-1.5 bg-danger-muted hover:bg-danger-muted/80 text-danger rounded text-body font-medium"
          >
            <Trash2 size={14} /> {t("memory.clearAll")}
          </button>
        </div>

        {stats?.degraded && (
          <div role="alert" className="mb-4 rounded border border-warning bg-warning-muted p-3 text-body text-warning">
            <p className="font-medium">{t("memory.globalDegraded")}</p>
            <p>{t("memory.globalDegradedHint")}</p>
            <details className="mt-1">
              <summary className="cursor-pointer">{t("recovery.details")}</summary>
              <p className="break-words">{stats.degraded.path}</p>
              <p className="break-words">{stats.degraded.reason}</p>
            </details>
          </div>
        )}

        {/* Stats */}
        {!isError && stats && langPairs && (
          <div className="flex gap-6 text-body text-text-muted mb-4">
            {!stats.degraded && <span className="text-text">{t("memory.globalEntries", { count: stats.global_entries })}</span>}
            <span className="text-text">{t("memory.projectEntries", { count: stats.project_entries })}</span>
            <span className="text-text">{t("memory.languagePairs", { count: langPairs.length })}</span>
          </div>
        )}

        {/* Search & Filter */}
        <div className="flex gap-3">
          <div className="flex-1 relative">
            <Search size={16} className="absolute left-3 top-1/2 -translate-y-1/2 text-text-muted" />
            <input
              aria-label={t("memory.searchPlaceholder")}
              value={searchInput}
              onChange={(e) => setSearchInput(e.target.value)}
              onKeyDown={(e) => e.key === "Enter" && handleSearch()}
              placeholder={t("memory.searchPlaceholder")}
              className="w-full pl-9 pr-3 py-2 border border-border rounded bg-surface text-body focus:outline-none focus:ring-2 focus:ring-accent-fg"
            />
          </div>
          <select
            aria-label={t("settings.glossary.langPair")}
            value={langPair ?? ""}
            onChange={(e) => { setLangPair(e.target.value || undefined); setOffset(0); }}
            className="px-3 py-2 border border-border rounded bg-surface text-body"
          >
            <option value="">{t("memory.allLanguages")}</option>
            {langPairs?.map((lp) => (
              <option key={lp} value={lp}>{lp}</option>
            ))}
          </select>
          <button
            onClick={handleSearch}
            className="px-4 py-2 bg-accent hover:bg-accent-hover text-white rounded text-body font-medium"
          >
            {t("common.search")}
          </button>
        </div>
      </div>

      {/* Table / page states */}
      <div className="flex-1 overflow-auto">
        {isError ? (
          <div role="alert" className="flex h-full flex-col items-center justify-center gap-3 px-6 text-center">
            <p className="font-medium text-danger">{t("memory.loadError")}</p>
            <p className="text-body text-text-muted">
              {errorMessage(error, t("common.tryAgain"))}
            </p>
            <button
              type="button"
              onClick={() => { void retry(); }}
              className="rounded bg-accent px-4 py-2 text-body font-medium text-white hover:bg-accent-hover"
            >
              {t("common.retry")}
            </button>
          </div>
        ) : isLoading ? (
          <div className="flex h-full items-center justify-center text-text-muted">
            {t("memory.loading")}
          </div>
        ) : entries.length === 0 ? (
          hasActiveFilter ? (
            <EmptyState
              title={t("memory.emptyFiltered.title")}
              description={t("memory.emptyFiltered.description")}
              actionLabel={t("memory.emptyFiltered.action")}
              onAction={handleClearSearch}
            />
          ) : (
            <EmptyState
              title={t("memory.empty.title")}
              description={t("memory.empty.description")}
            />
          )
        ) : (
          <table className="w-full text-body">
            <thead className="sticky top-0 bg-surface-muted border-b border-border">
              <tr className="text-left text-text-muted text-caption uppercase">
                <th className="px-4 py-2">{t("memory.col.source")}</th>
                <th className="px-4 py-2">{t("memory.col.translation")}</th>
                <th className="px-4 py-2 w-24">{t("memory.col.language")}</th>
                <th className="px-4 py-2 w-16 text-center">{t("memory.col.uses")}</th>
                <th className="px-4 py-2 w-36">{t("memory.col.lastUsed")}</th>
                <th className="px-4 py-2 w-12"></th>
              </tr>
            </thead>
            <tbody>
              {entries.map((entry, i) => (
                <tr
                  key={`${entry.source_hash}-${entry.lang_pair}-${i}`}
                  className="border-b border-border hover:bg-surface-muted"
                >
                  <td className="px-4 py-2 max-w-xs truncate" title={entry.source}>
                    {entry.source}
                  </td>
                  <td className="px-4 py-2 max-w-xs truncate" title={entry.translation}>
                    {entry.translation}
                  </td>
                  <td className="px-4 py-2">
                    <span className="px-2 py-0.5 bg-blue-100 dark:bg-blue-900/40 text-blue-700 dark:text-blue-300 rounded text-caption">
                      {entry.lang_pair}
                    </span>
                  </td>
                  <td className="px-4 py-2 text-center text-text-muted">{entry.uses}</td>
                  <td className="px-4 py-2 text-text-muted text-caption">
                    {formatDateTime(entry.last_used, locale)}
                  </td>
                  <td className="px-4 py-2">
                    <button
                      type="button"
                      aria-label={t("memory.deleteAria", { name: entry.source.trim() || entry.source_hash })}
                      onClick={() => setEntryToDelete({ hash: entry.source_hash, lp: entry.lang_pair })}
                      className="text-danger hover:bg-danger-muted"
                    >
                      <Trash2 size={14} />
                    </button>
                  </td>
                </tr>
              ))}
            </tbody>
          </table>
        )}
      </div>

      {/* Pagination */}
      {!isLoading && !isError && totalPages > 1 && (
        <div className="flex items-center justify-between px-6 py-3 border-t border-border bg-surface">
          <span className="text-body text-text-muted">
            {t("memory.showing", { from: offset + 1, to: Math.min(offset + PAGE_SIZE, total), total })}
          </span>
          <div className="flex gap-2">
            <button
              onClick={() => setOffset(Math.max(0, offset - PAGE_SIZE))}
              disabled={offset === 0}
              className="flex items-center gap-1 px-3 py-1.5 bg-surface-muted hover:bg-surface rounded text-body disabled:opacity-50"
            >
              <ChevronLeft size={14} /> {t("common.prev")}
            </button>
            <span className="px-3 py-1.5 text-body text-text-muted">
              {currentPage} / {totalPages}
            </span>
            <button
              onClick={() => setOffset(offset + PAGE_SIZE)}
              disabled={offset + PAGE_SIZE >= total}
              className="flex items-center gap-1 px-3 py-1.5 bg-surface-muted hover:bg-surface rounded text-body disabled:opacity-50"
            >
              {t("common.next")} <ChevronRight size={14} />
            </button>
          </div>
        </div>
      )}

      <ConfirmDialog
        open={entryToDelete !== null}
        title={t("memory.confirm.deleteTitle")}
        message={t("memory.confirm.deleteMessage")}
        confirmLabel={t("common.delete")}
        destructive
        onConfirm={handleDeleteConfirmed}
        onCancel={() => setEntryToDelete(null)}
      />
      <ConfirmDialog
        open={confirmClearAll}
        title={t("memory.confirm.clearTitle")}
        message={t("memory.confirm.clearMessage")}
        confirmLabel={t("memory.clearAll")}
        destructive
        onConfirm={handleClearAllConfirmed}
        onCancel={() => setConfirmClearAll(false)}
      />
    </div>
  );
}
