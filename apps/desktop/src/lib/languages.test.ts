/**
 * Lightweight asserts for languages (run: npx --yes tsx src/lib/languages.test.ts).
 */
import assert from "node:assert/strict";
import { LANGUAGES, languageCode, languageLabel, languageOptions } from "./languages.ts";

// Non-empty
assert.ok(LANGUAGES.length > 0, "language list must not be empty");

// No duplicate codes
const codes = LANGUAGES.map((l) => l.code);
assert.equal(new Set(codes).size, codes.length, "duplicate language codes");

// BCP-47-ish: lowercase primary subtag, optional title/upper region subtag (e.g. zh-CN, pt-BR)
const BCP47ISH = /^[a-z]{2,3}(-[A-Z][A-Za-z]{1,3})?$/;
for (const { code, label } of LANGUAGES) {
  assert.match(code, BCP47ISH, `code not BCP-47-ish: ${code}`);
  assert.ok(label.trim().length > 0, `empty label for ${code}`);
}

// Label lookup falls back to the code
assert.equal(languageLabel("es"), "Español");
assert.equal(languageLabel("xx"), "xx");

// A typed language becomes its code: from the list, by its own name or by its English or Spanish name
for (const [typed, code] of [
  [" es ", "es"], ["ES", "es"], ["pt-br", "pt-BR"], ["Español", "es"], ["日本語", "ja"],
  ["Spanish", "es"], ["francés", "fr"], ["Japanese", "ja"], ["ca", "ca"], ["es-MX", "es-MX"], ["zh_CN", "zh_CN"],
  ["Chinese", "zh-CN"], ["chino", "zh-CN"], ["Portuguese", "pt"],
  ["", ""], ["my language", ""], ["Swedish", ""], ["Spansh", ""], ["español de México", ""], ["../x", ""], ["x", ""], ["auto", ""],
]) assert.equal(languageCode(typed), code, typed);

// A code that the list does not have is still an option when it is in use
assert.equal(languageOptions("es"), LANGUAGES);
assert.equal(languageOptions(""), LANGUAGES);
assert.equal(languageOptions("auto"), LANGUAGES);
assert.deepEqual(languageOptions("es-MX")[0], { code: "es-MX", label: "es-MX" });
assert.equal(languageOptions("es-MX").length, LANGUAGES.length + 1);
assert.equal(languageOptions("es")[0].code, "es-MX", "it can be chosen again");

console.log("languages.test.ts: ok");
