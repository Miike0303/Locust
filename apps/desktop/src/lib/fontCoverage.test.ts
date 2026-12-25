import assert from "node:assert/strict";
import test from "node:test";
import type { FontCoverageReport } from "./api";
import { lettersWithoutFont } from "./fontCoverage.ts";

const font = (letters: string, missing_count = [...letters].length): FontCoverageReport => ({
	font_path: "fonts/a.ttf",
	font_name: null,
	total_unique_chars: 40,
	missing_chars: [...letters],
	missing_count,
	coverage_percent: 90,
	has_full_coverage: missing_count === 0,
});

test("only letters that no font has", () => {
	assert.deepEqual(lettersWithoutFont({ fonts: [font("ñ¿é")] }), ["ñ", "¿", "é"]);
	assert.deepEqual(lettersWithoutFont({ fonts: [font("bñ"), font("")] }), []);
	assert.deepEqual(lettersWithoutFont({ fonts: [font("bñ"), font("ñ¿")] }), ["ñ"]);
	// A font for icons has no letters at all.
	assert.deepEqual(lettersWithoutFont({ fonts: [font("aeñ"), font("ñ¿")] }), ["ñ", "¿"]);
	assert.deepEqual(lettersWithoutFont({ fonts: [font("aeñ")] }), []);
	assert.deepEqual(lettersWithoutFont({ fonts: [font(" \u00a0\u200bñ")] }), ["ñ"]);
});

test("nothing is said without knowing all the fonts", () => {
	assert.deepEqual(lettersWithoutFont({ fonts: [] }), []);
	assert.deepEqual(lettersWithoutFont({}), []);
	assert.deepEqual(
		lettersWithoutFont({ fonts: [font("ñ")], font_issues: [{ font_path: "b.ttf", message: "?" }] }),
		[],
	);
});
