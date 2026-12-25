/**
 * Canonical target-language list shared by Translation, Inject and Export modals.
 * Labels use the language's native name (the style already used in the UI).
 */

export interface LanguageOption {
  code: string;
  label: string;
}

export const LANGUAGES: readonly LanguageOption[] = [
  { code: "en", label: "English" },
  { code: "es", label: "Español" },
  { code: "ja", label: "日本語" },
  { code: "zh-CN", label: "简体中文" },
  { code: "zh-TW", label: "繁體中文" },
  { code: "ko", label: "한국어" },
  { code: "fr", label: "Français" },
  { code: "de", label: "Deutsch" },
  { code: "it", label: "Italiano" },
  { code: "pt", label: "Português" },
  { code: "pt-BR", label: "Português (Brasil)" },
  { code: "ru", label: "Русский" },
  { code: "nl", label: "Nederlands" },
  { code: "pl", label: "Polski" },
  { code: "tr", label: "Türkçe" },
  { code: "ar", label: "العربية" },
  { code: "vi", label: "Tiếng Việt" },
  { code: "th", label: "ไทย" },
  { code: "id", label: "Bahasa Indonesia" },
];

const others = new Set<string>();

/** The list, with the codes first that are in use and are not in it. They stay in it, to choose them again. */
export function languageOptions(inUse: string): readonly LanguageOption[] {
  if (inUse && inUse !== "auto" && !LANGUAGES.some((l) => l.code === inUse)) others.add(inUse);
  return others.size === 0 ? LANGUAGES : [...Array.from(others, (code) => ({ code, label: code })), ...LANGUAGES];
}

/**
 * The code of a language that somebody typed as a code or as a name: its own,
 * or the English or Spanish one, with or without the country. Empty when it
 * cannot be a language code.
 */
export function languageCode(typed: string): string {
  const text = typed.trim().toLowerCase();
  const names = ["en", "es"].map((locale) => new Intl.DisplayNames(locale, { type: "language" }));
  const known = LANGUAGES.find(({ code, label }) =>
    [code, label, ...names.flatMap((name) => [name.of(code), name.of(code.split("-")[0])])]
      .some((name) => name?.toLowerCase() === text));
  if (known) return known.code;
  return /^[a-z]{2,3}([-_][a-z0-9]{1,8})*$/.test(text) && text.length <= 35 ? typed.trim() : "";
}

/** Native label for a code; falls back to the code itself. */
export function languageLabel(code: string): string {
  return LANGUAGES.find((l) => l.code === code)?.label ?? code;
}
