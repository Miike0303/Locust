import { useState, useEffect, useRef, type KeyboardEvent } from "react";
import { useQuery } from "@tanstack/react-query";
import { Search, X, ChevronLeft, ChevronRight } from "lucide-react";
import clsx from "clsx";
import { useEditorStore } from "../stores/editorStore";
import { useProjectStore } from "../stores/projectStore";
import { getStringFacets, type StringStatus } from "../lib/api";
import {
	facetOptions,
	filePathFilterPatch,
	filePathOptionLabel,
	tagFilterPatch,
} from "../lib/stringFilterFacets";
import { useT } from "../lib/i18n";

import { StatusBadge, statusStyles } from "../lib/statusStyles";

import type { MessageKey } from "../lib/i18n";

const STATUSES: { labelKey: MessageKey; value: StringStatus | undefined }[] = [
	{ labelKey: "filter.all", value: undefined },
	{ labelKey: "filter.pending", value: "pending" },
	{ labelKey: "filter.translated", value: "translated" },
	{ labelKey: "filter.reviewed", value: "reviewed" },
	{ labelKey: "filter.approved", value: "approved" },
	{ labelKey: "filter.error", value: "error" },
];

interface FilterBarProps {
	total: number;
	showing: number;
}

export default function FilterBar({ total, showing }: FilterBarProps) {
	const t = useT();
	const projectPath = useProjectStore((s) => s.project?.path);
	const { filter, setFilter } = useEditorStore();
	const [searchInput, setSearchInput] = useState(filter.search || "");
	const storedSearch = useRef(filter.search);
	const [filePathDraft, setFilePathDraft] = useState(filter.file_path || "");
	const [tagDraft, setTagDraft] = useState(filter.tag || "");
	const { data: facets } = useQuery({
		queryKey: ["string-facets", projectPath],
		queryFn: getStringFacets,
		enabled: !!projectPath,
		staleTime: Infinity,
		retry: false,
	});
	const filePaths = facetOptions(facets?.file_paths);
	const tags = facetOptions(facets?.tags);

	useEffect(() => {
		// External search changes replace drafts without replaying them to the store.
		if (storedSearch.current !== filter.search) {
			storedSearch.current = filter.search;
			setSearchInput(filter.search || "");
			return;
		}
		if (searchInput === (filter.search || "")) return;
		const timer = setTimeout(() => {
			setFilter({ search: searchInput || undefined, offset: 0 });
		}, 300);
		return () => clearTimeout(timer);
	}, [searchInput, filter.search, setFilter]);

	useEffect(() => setFilePathDraft(filter.file_path || ""), [filter.file_path]);
	useEffect(() => setTagDraft(filter.tag || ""), [filter.tag]);

	const commitFilePath = () => {
		// The table shows only the name of a file. A name that one file has is enough.
		const typed = filePathDraft.trim();
		const named = filePaths.includes(typed) ? []
			: filePaths.filter((path) => filePathOptionLabel(path).toLowerCase() === typed.toLowerCase());
		const patch = filePathFilterPatch(named.length === 1 ? named[0] : typed);
		setFilePathDraft(patch.file_path || "");
		// Tab passes through the field: only a new value goes back to the first page.
		if (patch.file_path !== filter.file_path) setFilter(patch);
	};
	const commitTag = () => {
		const patch = tagFilterPatch(tagDraft);
		setTagDraft(patch.tag || "");
		if (patch.tag !== filter.tag) setFilter(patch);
	};
	const handleFacetKeyDown = (
		event: KeyboardEvent<HTMLInputElement>,
		committed: string,
		restore: (value: string) => void,
		commit: () => void,
	) => {
		if (event.key === "Enter") commit();
		else if (event.key === "Escape") {
			event.preventDefault();
			restore(committed);
		}
	};

	const hasFilters =
		filter.status || filter.search || filter.file_path || filter.tag;
	// Name every active filter: a pressed Pending chip alone is barely distinguishable.
	const statusKey = STATUSES.find(({ value }) => value && value === filter.status)?.labelKey;
	const activeFilters = [
		filter.status && (statusKey ? t(statusKey) : filter.status),
		filter.search && t("filter.activeSearch", { search: filter.search }),
		filter.file_path && `${t("filter.file")}: ${filter.file_path}`,
		filter.tag && `${t("filter.tag")}: ${filter.tag}`,
	].filter(Boolean).join(", ");
	const activeLabel = activeFilters ? t("filter.active", { filters: activeFilters }) : null;
	const offset = filter.offset ?? 0;
	const limit = filter.limit ?? 100;

	// Wrapping happens only between the status/search row and the facet/count group.
	return (
		<div className="flex flex-wrap items-center gap-2 p-2 border-b border-border bg-surface">
			<div className="flex shrink-0 gap-0.5">
				{STATUSES.map(({ labelKey, value }) => (
					<button
						key={labelKey}
						onClick={() => setFilter({ status: value, offset: 0 })}
						aria-pressed={filter.status === value}
						className={clsx(
							"px-2.5 py-0.5 rounded-full text-caption font-medium transition-colors focus:outline-none focus-visible:ring-2 focus-visible:ring-accent-fg",
							filter.status === value
								? value
									? `${statusStyles[value].chip} ${statusStyles[value].text}`
									: "bg-accent-muted text-accent-fg"
								: "text-text-muted hover:bg-surface-muted hover:text-text",
						)}
					>
						{value ? <StatusBadge status={value} labelKey={labelKey} /> : t(labelKey)}
					</button>
				))}
			</div>

			<div className="flex-1 relative min-w-40 max-w-sm">
				<Search
					size={16}
					className="absolute left-3 top-1/2 -translate-y-1/2 text-text-muted"
				/>
				<label htmlFor="editor-search" className="sr-only">{t("filter.searchLabel")}</label>
				<input
					id="editor-search"
					data-search-input
					type="text"
					value={searchInput}
					onChange={(e) => setSearchInput(e.target.value)}
					placeholder={t("filter.searchPlaceholder")}
					className="w-full pl-9 pr-3 py-1 text-body border border-border rounded-md bg-surface text-text placeholder:text-text-muted focus:outline-none focus:ring-2 focus:ring-accent-fg"
				/>
			</div>

			<div className="flex flex-1 flex-wrap items-center gap-2">
				<div className="flex items-center gap-1">
					<label
						htmlFor="file-path-filter"
						className="text-caption text-text-muted"
					>
						{t("filter.file")}
					</label>
					<input
						id="file-path-filter"
						list="file-path-filter-options"
						value={filePathDraft}
						onChange={(event) => {
							const value = event.target.value;
							setFilePathDraft(value);
							if (filePaths.includes(value))
								setFilter(filePathFilterPatch(value));
						}}
						onBlur={commitFilePath}
						onKeyDown={(event) =>
							handleFacetKeyDown(
								event,
								filter.file_path || "",
								setFilePathDraft,
								commitFilePath,
							)
						}
						placeholder={t("filter.anyFile")}
						className="w-32 rounded border border-border bg-surface px-2 py-0.5 text-body text-text"
					/>
					<datalist id="file-path-filter-options">
						{filePaths.map((path) => (
							<option key={path} value={path} label={filePathOptionLabel(path)} />
						))}
					</datalist>
				</div>

				<div className="flex items-center gap-1">
					<label
						htmlFor="tag-filter"
						className="text-caption text-text-muted"
					>
						{t("filter.tag")}
					</label>
					<input
						id="tag-filter"
						list="tag-filter-options"
						value={tagDraft}
						onChange={(event) => {
							const value = event.target.value;
							setTagDraft(value);
							if (tags.includes(value)) setFilter(tagFilterPatch(value));
						}}
						onBlur={commitTag}
						onKeyDown={(event) =>
							handleFacetKeyDown(event, filter.tag || "", setTagDraft, commitTag)
						}
						placeholder={t("filter.anyTag")}
						className="w-24 rounded border border-border bg-surface px-2 py-0.5 text-body text-text"
					/>
					<datalist id="tag-filter-options">
						{tags.map((tag) => (
							<option key={tag} value={tag} />
						))}
					</datalist>
				</div>

				{activeLabel && (
					<span
						data-active-filter=""
						title={activeLabel}
						className="max-w-60 truncate rounded-full bg-accent-muted px-2 py-0.5 text-caption font-medium text-accent-fg"
					>
						{activeLabel}
					</span>
				)}

				{hasFilters && (
					<button
						onClick={() => {
							setFilter({
								status: undefined,
								search: undefined,
								file_path: undefined,
								tag: undefined,
								offset: 0,
							});
							setSearchInput("");
						}}
						className="flex items-center gap-1 px-2 py-0.5 text-caption text-text-muted hover:text-text"
					>
						<X size={14} /> {t("common.clear")}
					</button>
				)}

				<div className="flex shrink-0 items-center gap-2 ml-auto">
					<span className="whitespace-nowrap text-caption text-text-muted">
						{total > 0
							? t("filter.results", {
									from: offset + 1,
									to: Math.min(offset + showing, total),
									total,
								})
							: t("filter.zeroResults")}
					</span>
					{(total > limit || offset > 0) && (
						<div className="flex items-center gap-0.5">
							<button
								onClick={() =>
									setFilter({
										offset: Math.max(
											0,
											Math.min(offset - limit, (Math.ceil(total / limit) - 1) * limit),
										),
									})
								}
								type="button"
								aria-label={t("filter.previousPage")}
								disabled={offset === 0}
								className="p-1 text-text-muted hover:text-text disabled:opacity-30 focus:outline-none focus:ring-2 focus:ring-accent-fg rounded"
							>
								<ChevronLeft size={14} />
							</button>
							<button
								onClick={() =>
									setFilter({
										offset: offset + limit,
									})
								}
								type="button"
								aria-label={t("filter.nextPage")}
								disabled={offset + limit >= total}
								className="p-1 text-text-muted hover:text-text disabled:opacity-30 focus:outline-none focus:ring-2 focus:ring-accent-fg rounded"
							>
								<ChevronRight size={14} />
							</button>
						</div>
					)}
				</div>
			</div>
		</div>
	);
}
