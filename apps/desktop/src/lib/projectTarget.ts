import { getStats, getTranslationRuns } from "./api";
import { readProjectLanguages } from "./translationDefaults";

/** Without the country: `es` and `es-MX` can share a project, the two Chinese scripts cannot. */
function family(code: string): string {
  const text = code.trim().toLowerCase().replace(/_/g, "-");
  const primary = text.split("-")[0];
  return primary === "zh" && /-(tw|hk|mo|hant)\b/.test(text) ? "zh-hant" : primary;
}

/**
 * The language that the open project is translated into, when it is not `target`.
 * A project holds one language: a job for another one would mix both, and leave
 * the finished rows in the first.
 */
export async function otherTranslationTarget(projectKey: string, target: string): Promise<string | null> {
  const stats = await getStats();
  if (stats.translated + stats.reviewed + stats.approved === 0) return null;
  const run = (await getTranslationRuns()).find(({ strings_translated }) => strings_translated > 0);
  const held = run?.target_lang ?? readProjectLanguages(projectKey)?.target;
  return held && family(held) !== family(target) ? held : null;
}
