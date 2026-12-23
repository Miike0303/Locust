/**
 * Persist Inject modal register-lang preferences (menu label override).
 * Mirrors CLI `--label` convenience across sessions, one label per language.
 */

import { browserStorage, type StringStorage } from "./storage";
export type { StringStorage } from "./storage";

const regLabelKey = (lang: string) => `locust.inject.regLabel.${lang}`;

/** Last non-empty menu label override of this language, or `""`. */
export function loadRegLabelOverride(lang: string, storage?: StringStorage | null): string {
  const s = storage === undefined ? browserStorage() : storage;
  if (!s) return "";
  try {
    return (s.getItem(regLabelKey(lang)) || "").trim();
  } catch {
    return "";
  }
}

/**
 * Remember optional register-lang `--label` text.
 * Empty / whitespace clears the stored value.
 */
export function rememberRegLabelOverride(
  lang: string,
  label: string,
  storage?: StringStorage | null
): void {
  const s = storage === undefined ? browserStorage() : storage;
  if (!s) return;
  try {
    const t = label.trim();
    if (t) s.setItem(regLabelKey(lang), t);
    else s.removeItem(regLabelKey(lang));
  } catch {
    /* ignore quota / private mode */
  }
}
