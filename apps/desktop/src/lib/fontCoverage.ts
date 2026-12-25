import type { ValidationResponse } from "./api";

/**
 * Characters of the translated game that no font in its folder has. Fonts
 * without basic letters are for icons. A font that could not be read may have
 * the characters.
 */
export function lettersWithoutFont({
	fonts = [],
	font_issues = [],
}: Partial<Pick<ValidationResponse, "fonts" | "font_issues">>): string[] {
	if (font_issues.length > 0) return [];
	const [first = [], ...others] = fonts
		.map((font) => font.missing_chars)
		.filter((letters) => !(letters.includes("a") && letters.includes("e")));
	const sets = others.map((letters) => new Set(letters));
	return first.filter(
		(letter) => /[\p{L}\p{N}\p{P}\p{S}]/u.test(letter) && sets.every((letters) => letters.has(letter)),
	);
}
