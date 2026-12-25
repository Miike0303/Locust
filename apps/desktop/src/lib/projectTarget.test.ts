import assert from "node:assert/strict";
import { after, beforeEach, test } from "node:test";
import { registerHooks } from "node:module";

const h = { stats: {} as object, runs: [] as object[] };
(globalThis as any).__projectTarget = h;
registerHooks({
  load(url, context, nextLoad) {
    return url.replace(/\\/g, "/").endsWith("/src/lib/api.ts") ? { format: "module", shortCircuit: true, source: `
      const h=globalThis.__projectTarget;
      export const getStats=async()=>h.stats; export const getTranslationRuns=async()=>h.runs;` } : nextLoad(url, context);
  },
});
const stored = new Map<string, string>();
Object.defineProperty(globalThis, "localStorage", { configurable: true, value: {
  getItem: (key: string) => stored.get(key) ?? null, setItem: (key: string, value: string) => { stored.set(key, value); },
} });
after(() => { Reflect.deleteProperty(globalThis, "localStorage"); });
const { otherTranslationTarget } = await import("./projectTarget");
const { saveProjectLanguages } = await import("./translationDefaults");

const run = (target_lang: string, strings_translated = 5) => ({ target_lang, strings_translated });
beforeEach(() => {
  stored.clear();
  h.stats = { total: 9, pending: 4, translated: 3, reviewed: 1, approved: 1, error: 0 };
  h.runs = [run("es")];
});

test("a project that holds another language is found", async () => {
  assert.equal(await otherTranslationTarget("game", "en"), "es");
  assert.equal(await otherTranslationTarget("game", "es"), null);
  // The newest run that wrote something decides, not a start that failed.
  h.runs = [run("en", 0), run("fr"), run("es")];
  assert.equal(await otherTranslationTarget("game", "en"), "fr");
});

test("a project without translations takes any language", async () => {
  h.stats = { total: 9, pending: 9, translated: 0, reviewed: 0, approved: 0, error: 0 };
  assert.equal(await otherTranslationTarget("game", "en"), null);
});

test("without a finished run the saved languages decide", async () => {
  h.runs = [];
  assert.equal(await otherTranslationTarget("game", "en"), null, "nothing is known");
  saveProjectLanguages("game", { source: "ja", target: "de" });
  assert.equal(await otherTranslationTarget("game", "en"), "de");
  assert.equal(await otherTranslationTarget("another", "en"), null);
});

test("the country does not make another language, except for Chinese", async () => {
  for (const [held, target, expected] of [
    ["es", "es-MX", null], ["pt-BR", "pt", null], ["ES", "es", null],
    ["zh-CN", "zh-TW", "zh-CN"], ["zh_CN", "zh-CN", null], ["zh", "zh-Hans", null], ["zh_Hant_HK", "zh-TW", null],
  ] as const) {
    h.runs = [run(held)];
    assert.equal(await otherTranslationTarget("game", target), expected, `${held} ${target}`);
  }
});
