/**
 * Shared translation-run defaults for TranslationModal and QueuePanel.
 *
 * Priority per field: last-used values (localStorage) > Settings config
 * defaults (default_provider, default_source_lang, …) > sane fallbacks.
 * For an open project its own languages come first, and the source language
 * of another game is never proposed.
 *
 * The resolve/coerce functions are pure so they run under node for
 * `npm run test:unit`; localStorage access is isolated in the
 * read/save helpers below (browser only).
 */

import {
	resolveProviderReadiness,
	type ProviderReadinessConfig,
	type ProviderReadinessMeta,
} from "./providerReadiness";

/** Subset of AppConfig (src/lib/api.ts) this module needs — kept structural so tests don't import api.ts. */
export interface TranslationDefaultsConfig {
  default_provider?: string | null;
  default_source_lang?: string;
  default_target_lang?: string;
  default_batch_size?: number | null;
  default_cost_limit?: number | null;
}

/** Last-used values persisted in localStorage (all optional; legacy entries only carry source/target). */
export interface LastUsedTranslationPrefs {
  /** New saves distinguish deliberate 40/3 choices from legacy factory defaults. */
  tuningVersion?: 1;
  provider?: string;
  source?: string;
  target?: string;
  batchSize?: number;
  /** Parallel batches; queue and translate dialog share last-used when set. */
  maxConcurrent?: number;
  /** Raw input value; "" means an explicit "no limit". */
  costLimit?: string;
}

export interface TranslationDefaults {
  /** May be "" when neither last-used nor config name one — coerce against the provider list. */
  providerId: string;
  sourceLang: string;
  targetLang: string;
  batchSize: number | undefined;
  maxConcurrent: number | undefined;
  /** Raw input value; "" = no limit. */
  costLimit: string;
}

function nonEmpty(value: unknown): string | null {
  return typeof value === "string" && value !== "" ? value : null;
}

function validBatch(value: unknown): number | null {
  if (typeof value !== "number" || !Number.isFinite(value) || value < 1) return null;
  return Math.floor(value);
}

function migrateLegacyTuning(prefs: LastUsedTranslationPrefs): LastUsedTranslationPrefs {
  if (prefs.tuningVersion === 1) return prefs;
  // Both dialogs saved factory batch 40 / concurrency 3 on every start, even untouched.
  return {
    ...prefs,
    batchSize: prefs.batchSize === 40 ? undefined : prefs.batchSize,
    maxConcurrent: prefs.maxConcurrent === 3 ? undefined : prefs.maxConcurrent,
    tuningVersion: 1,
  };
}

export interface ProjectLanguages {
  source: string;
  target: string;
}

/** Factory values of AppConfig (core/config.rs), saved in every config file: not a choice of the user. */
const FACTORY_SOURCE = "ja";
const FACTORY_TARGET = "en";

/** What the open project says about its languages. */
export interface ProjectLanguageContext {
  /** From {@link detectSourceLanguage}; null when the sample is inconclusive. */
  detectedSource?: string | null;
  /** Current UI locale, used as the target when the configured one equals the source. */
  uiLocale?: string;
  /** From {@link readProjectLanguages}: the languages of its last translation. */
  own?: ProjectLanguages | null;
}

const MIN_LETTERS = 20;

/**
 * Guess a project's source language from a sample of its source strings by
 * script: kana -> ja, hangul -> ko, CJK ideographs without kana -> zh-CN,
 * Cyrillic -> ru, unaccented Latin -> en. Accented Latin (es/fr/de/...) and
 * small samples return null: the caller then keeps its other defaults.
 */
export function detectSourceLanguage(samples: readonly string[]): string | null {
  let kana = 0, hangul = 0, han = 0, cyrillic = 0, latin = 0, accented = 0, letters = 0;
  for (const text of samples) {
    for (const ch of text) {
      const c = ch.codePointAt(0)!;
      if (c >= 0x3040 && c <= 0x30ff) kana++;
      else if ((c >= 0xac00 && c <= 0xd7af) || (c >= 0x1100 && c <= 0x11ff)) hangul++;
      else if (c >= 0x4e00 && c <= 0x9fff) han++;
      else if (c >= 0x0400 && c <= 0x04ff) cyrillic++;
      else if ((c >= 0x41 && c <= 0x5a) || (c >= 0x61 && c <= 0x7a)) latin++;
      else if (c >= 0xc0 && c <= 0x24f && c !== 0xd7 && c !== 0xf7) { latin++; accented++; }
      else continue;
      letters++;
    }
  }
  if (letters < MIN_LETTERS) return null;
  const share = (n: number) => n / letters;
  if (kana > 0 && share(kana + han) >= 0.5) return "ja";
  if (share(hangul) >= 0.5) return "ko";
  if (share(han) >= 0.5) return "zh-CN";
  if (share(cyrillic) >= 0.5) return "ru";
  if (share(latin) >= 0.8 && accented / Math.max(latin, 1) < 0.005) return "en";
  return null;
}

function targetDifferentFrom(source: string, preferred: string, uiLocale?: string): string {
  if (preferred !== source) return preferred;
  for (const candidate of [uiLocale, "en", "es"]) {
    if (candidate && candidate !== source) return candidate;
  }
  return preferred;
}

export function resolveTranslationDefaults(
  config?: TranslationDefaultsConfig | null,
  lastUsed?: LastUsedTranslationPrefs | null,
  project?: ProjectLanguageContext | null,
): TranslationDefaults {
  const tuning = migrateLegacyTuning(lastUsed ?? {});
  const costLimit =
    typeof lastUsed?.costLimit === "string"
      ? lastUsed.costLimit
      : typeof config?.default_cost_limit === "number" && Number.isFinite(config.default_cost_limit)
        ? String(config.default_cost_limit)
        : "";

  // What the open project was translated with, then its own text, outrank a global default.
  const own = project?.own;
  const detected = own ? null : nonEmpty(project?.detectedSource);
  let configSource = nonEmpty(config?.default_source_lang);
  let configTarget = nonEmpty(config?.default_target_lang);
  if (project && configSource === FACTORY_SOURCE) configSource = null;
  if (configTarget === FACTORY_TARGET) configTarget = nonEmpty(project?.uiLocale) ?? configTarget;
  const sourceLang =
    own?.source ?? detected ?? (project ? null : nonEmpty(lastUsed?.source)) ?? configSource ?? "auto";
  const preferredTarget =
    own?.target ?? nonEmpty(lastUsed?.target) ?? configTarget ?? "es";

  return {
    providerId: nonEmpty(lastUsed?.provider) ?? nonEmpty(config?.default_provider) ?? "",
    sourceLang,
    targetLang: project && !own && sourceLang !== "auto"
      ? targetDifferentFrom(sourceLang, preferredTarget, project?.uiLocale)
      : preferredTarget,
    batchSize: validBatch(tuning.batchSize)
      ?? validBatch(config?.default_batch_size === 40 ? undefined : config?.default_batch_size)
      ?? undefined,
    // Leave automatic tuning to core so changing providers uses its defaults.
    maxConcurrent: validBatch(tuning.maxConcurrent) ?? undefined,
    costLimit,
  };
}

/** Shape shared by TranslationModal and QueuePanel when calling startTranslation. */
export type TranslationStartForm = {
  providerId: string;
  fallbackIds: string[];
  sourceLang: string;
  targetLang: string;
  batchSize: number | undefined;
  maxConcurrent: number | undefined;
  /** Raw; empty string → null cost limit. */
  costLimit: string;
  gameContext: string;
  filePaths?: readonly string[];
  entryIds?: readonly string[];
  filePriority?: readonly string[];
};

export function buildTranslationStartParams(form: TranslationStartForm): {
  provider_id: string;
  fallback_provider_ids?: string[];
  options: {
    source_lang: string;
    target_lang: string;
    batch_size?: number;
    max_concurrent?: number;
    cost_limit_usd: number | null;
    game_context: string | null;
    use_glossary: boolean;
    use_memory: boolean;
    skip_approved: boolean;
    file_paths?: string[];
    entry_ids?: string[];
    file_priority?: string[];
  };
} {
  const rawCost = form.costLimit.trim();
  const cost_limit_usd = rawCost === "" ? null : Number(rawCost);
  if (cost_limit_usd !== null && (!Number.isFinite(cost_limit_usd) || cost_limit_usd < 0)) {
    throw new Error("cost limit must be finite and non-negative");
  }
  const max_concurrent = validBatch(form.maxConcurrent);
  const batch_size = validBatch(form.batchSize);
  const fallbacks = form.fallbackIds.filter(
    (id) => typeof id === "string" && id.length > 0 && id !== form.providerId,
  );
  return {
    provider_id: form.providerId,
    ...(fallbacks.length > 0 ? { fallback_provider_ids: fallbacks } : {}),
    options: {
      source_lang: form.sourceLang,
      target_lang: form.targetLang,
      ...(batch_size !== null ? { batch_size } : {}),
      ...(max_concurrent !== null ? { max_concurrent } : {}),
      cost_limit_usd,
      game_context: form.gameContext.trim() || null,
      use_glossary: true,
      use_memory: true,
      skip_approved: true,
      ...(form.filePaths !== undefined ? { file_paths: [...new Set(form.filePaths)] } : {}),
      ...(form.entryIds !== undefined ? { entry_ids: [...new Set(form.entryIds)] } : {}),
      ...(form.filePriority?.length ? { file_priority: [...new Set(form.filePriority)] } : {}),
    },
  };
}

function firstReadyProviderId(
	providers: readonly ProviderReadinessMeta[],
	config?: ProviderReadinessConfig | null,
): string {
	const ready = providers.find(
		(p) => resolveProviderReadiness(p.id, providers, config).ready,
	);
	return ready?.id ?? providers[0]?.id ?? "";
}

/** Keep the id when it is listed and ready; otherwise prefer the first ready provider. */
export function coerceProviderId(
	id: string,
	providers: readonly ProviderReadinessMeta[] | null | undefined,
	config?: ProviderReadinessConfig | null,
): string {
	if (!providers || providers.length === 0) return id;
	if (
		providers.some((p) => p.id === id) &&
		resolveProviderReadiness(id, providers, config).ready
	) {
		return id;
	}
	const fallback = firstReadyProviderId(providers, config);
	return fallback || id;
}

// ─── localStorage persistence (browser only) ───────────────────────────────

/** Historical key — legacy entries hold `{ source, target }` and still parse. */
export const TRANSLATION_PREFS_KEY = "locust.translation.langs";

/** Shared by TranslationModal and QueuePanel. */
export const FALLBACK_STORAGE_KEY = "locust.translation.fallbacks";

export function readTranslationFallbacks(): string[] {
  try {
    const v = JSON.parse(localStorage.getItem(FALLBACK_STORAGE_KEY) || "[]");
    return Array.isArray(v)
      ? v.filter((x: unknown): x is string => typeof x === "string" && x.length > 0)
      : [];
  } catch {
    return [];
  }
}

export function saveTranslationFallbacks(ids: string[]): void {
  try {
    localStorage.setItem(FALLBACK_STORAGE_KEY, JSON.stringify(ids));
  } catch {
    /* best effort */
  }
}

export function readLastUsedTranslationPrefs(): LastUsedTranslationPrefs {
  try {
    const v = JSON.parse(localStorage.getItem(TRANSLATION_PREFS_KEY) || "{}");
    return v && typeof v === "object" ? migrateLegacyTuning(v as LastUsedTranslationPrefs) : {};
  } catch {
    return {};
  }
}

export function saveLastUsedTranslationPrefs(prefs: LastUsedTranslationPrefs): void {
  try {
    localStorage.setItem(
      TRANSLATION_PREFS_KEY,
      JSON.stringify({ ...readLastUsedTranslationPrefs(), ...prefs, tuningVersion: 1 })
    );
  } catch {
    /* best effort */
  }
}

/** `[project key, languages]`, newest first. */
const PROJECT_LANGUAGES_KEY = "locust.translation.projects";
const MAX_PROJECTS = 200;

function readAllProjectLanguages(): [string, ProjectLanguages][] {
  try {
    const saved: unknown = JSON.parse(localStorage.getItem(PROJECT_LANGUAGES_KEY) || "[]");
    return Array.isArray(saved)
      ? saved.filter((item) => Array.isArray(item) && nonEmpty(item[0]) && nonEmpty(item[1]?.source) && nonEmpty(item[1]?.target))
      : [];
  } catch {
    return [];
  }
}

/** The languages of the last translation of a project, by its `draftProjectKey`. */
export function readProjectLanguages(projectKey: string): ProjectLanguages | null {
  return readAllProjectLanguages().find(([key]) => key === projectKey)?.[1] ?? null;
}

export function saveProjectLanguages(projectKey: string, { source, target }: ProjectLanguages): void {
  const others = readAllProjectLanguages().filter(([key]) => key !== projectKey);
  try {
    localStorage.setItem(PROJECT_LANGUAGES_KEY, JSON.stringify([[projectKey, { source, target }], ...others].slice(0, MAX_PROJECTS)));
  } catch {
    /* best effort */
  }
}

/** The target of a project, or of the last translation of any game. */
export function readTranslationTarget(projectKey: string): string | undefined {
  return readProjectLanguages(projectKey)?.target ?? readLastUsedTranslationPrefs().target;
}
