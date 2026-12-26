/**
 * Lightweight asserts (run: npx --yes tsx src/lib/i18n/i18n.test.ts).
 */
import assert from "node:assert/strict";
import { test } from "node:test";
import { readFileSync, readdirSync } from "node:fs";
import ts from "typescript";
import { en } from "./en.ts";
import { es } from "./es.ts";
import { setLocale, t, translate } from "./index.ts";
import { formatDescriptionKey } from "../formatDescriptions.ts";
import { projectOpenMergeNotice } from "../projectOpenMerge.ts";

const enKeys = Object.keys(en).sort();
const esKeys = Object.keys(es).sort();
assert.deepEqual(esKeys, enKeys, "en and es must have identical key sets");
assert.ok(enKeys.length > 0, "catalog is not empty");

setLocale("en");
assert.equal(
  t("api.unreachable", { base: "http://localhost:7842/api" }),
  "Cannot reach Locust at http://localhost:7842/api. Make sure the app is running.",
);

assert.equal(
  t("settings.history.totalRuns", { count: 1 }),
  "Total (1 run)",
);
assert.equal(
  t("settings.history.totalRuns", { count: 2 }),
  "Total (2 runs)",
);

// Unknown keys still fall through at runtime via translate(); t() is MessageKey-typed.
assert.equal(translate(en, "en", "this.key.does.not.exist"), "this.key.does.not.exist");
assert.doesNotThrow(() => translate(en, "en", "also.missing", { count: 3, name: "x" }));

// Pure translator: interpolation + plural without mutating module locale
assert.equal(
  translate(
    { "hello.name": "Hello, {name}" },
    "en",
    "hello.name",
    { name: "Ada" },
  ),
  "Hello, Ada",
);

for (const value of [String.raw`C:\$&\game`, "a$$b", "$`", "$'"]) {
  test(`interpolation preserves replacement characters in ${JSON.stringify(value)}`, () => {
    assert.equal(
      translate({ message: "Before {path} after {path}." }, "en", "message", { path: value }),
      `Before ${value} after ${value}.`,
    );
  });
}

test("interpolation only substitutes placeholders in the original template", () => {
  for (const vars of [
    { path: String.raw`C:\{name}\game`, name: "Ada" },
    { name: "Ada", path: String.raw`C:\{name}\game` },
  ]) {
    assert.equal(
      translate({ message: "{name}: {path}; {missing}" }, "en", "message", vars),
      String.raw`Ada: C:\{name}\game; {missing}`,
    );
  }
});

test("interpolation only uses own, literal variable names", () => {
  assert.equal(
    translate({ message: "{a.b} {axb} {toString} {count}" }, "en", "message", { "a.b": "literal", count: 0 }),
    "literal {axb} {toString} 0",
  );
});
assert.equal(
  translate(
    {
      "item.count.one": "{count} item",
      "item.count.other": "{count} items",
    },
    "en",
    "item.count",
    { count: 1 },
  ),
  "1 item",
);
assert.equal(
  translate(
    {
      "item.count.one": "{count} item",
      "item.count.other": "{count} items",
    },
    "en",
    "item.count",
    { count: 5 },
  ),
  "5 items",
);

// Format cards: translated user-facing descriptions, no developer notes. A test of
// crates/formats checks that each registered format has one.
for (const id of Object.keys(en).filter(key => key.startsWith("format.desc.")).map(key => key.slice("format.desc.".length))) {
  const key = formatDescriptionKey(id);
  assert.ok(key, id);
  for (const locale of ["en", "es"] as const) {
    const text = translate(locale === "en" ? en : es, locale, key);
    assert.ok(text.length > 0 && text !== key, `${locale} ${id}`);
    assert.doesNotMatch(text, /synthetic|XOR|0x|FE FE/i, `${locale} ${id}: ${text}`);
  }
  assert.notEqual(es[key], en[key], `es ${id} is untranslated`);
}
assert.equal(formatDescriptionKey("some-future-format"), null);

// FilterBar inputs are w-32 (file) and w-24 (tag) at 11px; longer placeholders
// were clipped ("Cualquier archivc"). The "File"/"Tag" label sits beside them.
for (const catalog of [en, es]) {
  assert.ok(catalog["filter.anyFile"].length <= 14, catalog["filter.anyFile"]);
  assert.ok(catalog["filter.anyTag"].length <= 10, catalog["filter.anyTag"]);
}

setLocale("es");
assert.equal(t("welcome.recentCount", { count: 1 }), "1 proyecto reciente");
assert.equal(t("welcome.recentCount", { count: 3 }), "3 proyectos recientes");
setLocale("en");
assert.equal(t("welcome.recentCount", { count: 1 }), "1 recent project");
assert.equal(t("welcome.recentCount", { count: 3 }), "3 recent projects");

// Activity-log copy must be translated at the call site, including conditional
// branches. Parse TypeScript so multiline calls and commas in templates cannot
// hide an English message from the regression check. Diagnostics are excluded.
const untranslatedLogs: string[] = [];
const activityKeysUsed = new Set<string>();
let logCallCount = 0;
function hasLiteralMessage(node: ts.Expression): boolean {
  if (ts.isParenthesizedExpression(node)) return hasLiteralMessage(node.expression);
  if (ts.isConditionalExpression(node)) {
    return hasLiteralMessage(node.whenTrue) || hasLiteralMessage(node.whenFalse);
  }
  if (ts.isBinaryExpression(node)) {
    return hasLiteralMessage(node.left) || hasLiteralMessage(node.right);
  }
  return ts.isStringLiteralLike(node) || ts.isTemplateExpression(node);
}
function scanActivityLogs(directory: URL): void {
  for (const entry of readdirSync(directory, { withFileTypes: true })) {
    const url = new URL(entry.name + (entry.isDirectory() ? "/" : ""), directory);
    if (entry.isDirectory()) {
      scanActivityLogs(url);
      continue;
    }
    if (!/\.tsx?$/.test(entry.name) || /\.test\.tsx?$/.test(entry.name)) continue;
    const source = ts.createSourceFile(url.pathname, readFileSync(url, "utf8"), ts.ScriptTarget.Latest, true);
    function visit(node: ts.Node): void {
      if (ts.isCallExpression(node) && ts.isIdentifier(node.expression)) {
        if (node.expression.text === "addLog") {
          logCallCount++;
          const message = node.arguments[1];
          if (message && hasLiteralMessage(message)) {
            const line = source.getLineAndCharacterOfPosition(message.getStart(source)).line + 1;
            untranslatedLogs.push(`${source.fileName.split("/src/")[1]}:${line}`);
          }
        }
        if (node.expression.text === "t") {
          function collectKeys(key: ts.Node): void {
            if (ts.isStringLiteralLike(key) && key.text.startsWith("activity.")) activityKeysUsed.add(key.text);
            ts.forEachChild(key, collectKeys);
          }
          if (node.arguments[0]) collectKeys(node.arguments[0]);
        }
      }
      ts.forEachChild(node, visit);
    }
    visit(source);
  }
}
scanActivityLogs(new URL("../../", import.meta.url));
assert.ok(logCallCount >= 67, "scan must cover all existing activity-log calls");
assert.deepEqual(untranslatedLogs, [], "addLog message arguments must use i18n (detail/source are diagnostics)");
for (const key of activityKeysUsed) {
  for (const catalog of [en, es]) {
    const keys = Object.keys(catalog);
    assert.ok(keys.includes(key) || (keys.includes(`${key}.one`) && keys.includes(`${key}.other`)), `missing activity key: ${key}`);
  }
}
const activityKeys = enKeys.filter(key => key.startsWith("activity."));
assert.ok(activityKeys.length > 0, "activity-log catalog entries must exist");
for (const key of activityKeys) {
  const messageKey = key as keyof typeof en;
  const placeholders = (value: string) => [...value.matchAll(/\{(\w+)\}/g)].map(match => match[1]).sort();
  assert.deepEqual(placeholders(es[messageKey]), placeholders(en[messageKey]), `placeholder parity: ${key}`);
  const stem = key.replace(/\.(one|other)$/, "");
  assert.ok(activityKeysUsed.has(stem) || activityKeysUsed.has(key), `unused activity key: ${key}`);
  if (en[messageKey].includes("{count}")) {
    assert.match(key, /\.(one|other)$/, `counted activity messages must use plural forms: ${key}`);
    assert.ok(enKeys.includes(`${stem}.one`) && enKeys.includes(`${stem}.other`), `incomplete plural pair: ${stem}`);
  }
  // Every new entry renders all its placeholders, including plural selection.
  for (const locale of ["en", "es"] as const) {
    const catalog = locale === "en" ? en : es;
    for (const count of [0, 1, 2]) {
      const vars = Object.fromEntries(placeholders(catalog[messageKey]).map(name => [name, name === "count" ? count : `sample-${name}`]));
      const rendered = translate(catalog, locale, stem, vars);
      assert.notEqual(rendered, stem, `${locale}: ${stem}`);
      assert.doesNotMatch(rendered, /\{\w+\}/, `${locale}: unresolved placeholder in ${stem}`);
    }
  }
}

setLocale("es");
assert.equal(t("activity.project.openFailed"), "No se pudo abrir el proyecto");
assert.equal(t("activity.queue.started", { count: 0 }), "Cola iniciada: 0 proyectos");
assert.equal(t("activity.queue.started", { count: 1 }), "Cola iniciada: 1 proyecto");
assert.equal(t("activity.queue.started", { count: 3 }), "Cola iniciada: 3 proyectos");
assert.equal(t("activity.queue.completedWithIssues", {
  name: "Juego", count: 1, issues: t("activity.count.validationIssues", { count: 2 }),
}), "Completado: Juego (1 cadena, 2 problemas de validación)");
assert.equal(t("activity.queue.completedWithIssues", {
  name: "Juego", count: 2, issues: t("activity.count.validationIssues", { count: 1 }),
}), "Completado: Juego (2 cadenas, 1 problema de validación)");
assert.equal(t("activity.import.completed", {
  format: "po",
  applied: t("activity.import.applied", { count: 1 }),
  skipped: t("activity.import.skipped", { count: 0 }),
  outdated: t("activity.import.outdated", { count: 2 }),
}), "Importación po: 1 traducción aplicada, 0 traducciones omitidas, 2 textos originales desactualizados");
assert.equal(t("activity.project.openedDb", { name: "Juego", count: 1, db: "C:\\juego\\saved.locust.db" }),
  "Se abrió la base de datos del proyecto Juego (1 cadena) desde C:\\juego\\saved.locust.db");
assert.equal(projectOpenMergeNotice({
  project_name: "Juego", format_name: "Ren'Py", total_strings: 1, added: 1,
  updated: 0, stale_source_reset: 1, removed: 2, preserved_translations: 1,
}, t).logMessage, "Se abrió Juego (Ren'Py, 1 cadena): 1 cadena nueva, 0 cadenas actualizadas, 1 traducción devuelta a pendiente, 2 cadenas eliminadas, 1 traducción conservada");
setLocale("en");
assert.equal(t("activity.project.openFailed"), "Failed to open project");
assert.equal(t("activity.queue.started", { count: 1 }), "Queue started: 1 project");
assert.equal(t("activity.queue.started", { count: 3 }), "Queue started: 3 projects");
console.log(`activity log i18n: ${logCallCount} calls checked; ${activityKeys.length} bilingual keys checked`);
console.log("i18n.test.ts: ok");

for (const [locale, catalog] of [["en", en], ["es", es]] as const) {
  test(`Rule95 publishing guidance identifies PowerShell in ${locale}`, () => {
    assert.match(catalog["patch.publish.commandHint"], /\bPowerShell\b/);
  });
}

// S31 wording: one formal register and one name per concept.
const placeholderSet = (value: string) => [...value.matchAll(/\{(\w+)\}/g)].map(match => match[1]).sort();
// Unambiguous second-person (tú) forms: possessives, 2nd-person verbs and tú imperatives.
const TU_FORM = /(?:^|[^\p{L}])(?:[Tt]u|[Tt]us|[Pp]uedes|[Pp]uedas|[Cc]ompartes|Mantén|Abre|Elige|[Ss]elecciona|Introduce|[Rr]evisa|Reintenta|Habilita|Restaura|Exporta|Cierra|Vuelve|Configúralo|Restáuralas|Corrígelos|Termínala|cancélala|Revísalos|Revísalas|déjalo|sal|pulsa|Repara|[Ee]xtrae|[Ee]xtráelo|Elimina|Comprueba|Traduce|márcala|Crea|Usa)(?=$|[^\p{L}])/u;
// Third-person descriptions that share a spelling with a tú imperative ("Locust uses…", "Replace creates…").
const THIRD_PERSON_DESCRIPTIONS = new Set(["fastWorkflow.description", "estimate.scope", "inject.hint.replace"]);

test("Spanish catalog addresses the user as usted", () => {
  const tuForms = Object.entries(es)
    .filter(([key, value]) => !THIRD_PERSON_DESCRIPTIONS.has(key) && TU_FORM.test(value))
    .map(([key, value]) => `${key}: ${value}`);
  assert.deepEqual(tuForms, []);
  // Third-person entries are exempt from the word scan only; they must not address the user as tú.
  for (const key of THIRD_PERSON_DESCRIPTIONS) {
    assert.doesNotMatch(es[key as keyof typeof es], /(?:^|[^\p{L}])(?:tu|tus|puedes|puedas)(?=$|[^\p{L}])/u, key);
  }
});

test("recovery and injection copy say inject, never insertion", () => {
  for (const key of enKeys.filter(key => key.startsWith("recovery.")) as (keyof typeof en)[]) {
    assert.doesNotMatch(en[key], /insert/i, `en ${key}`);
    assert.doesNotMatch(es[key], /inser/i, `es ${key}`);
  }
  const insertion = Object.entries(es)
    .filter(([, value]) => /inserci|insertar/i.test(value))
    .map(([key]) => key);
  assert.deepEqual(insertion, []);
});

test("Spanish uses idioma puente and proyecto puente instead of Pivotar or proyecto intermedio", () => {
  const calques = Object.entries(es).filter(([, value]) => /pivot|proyecto intermedio/i.test(value)).map(([key]) => key);
  assert.deepEqual(calques, []);
  assert.match(es["editor.pivot"], /idioma puente/i);
  assert.match(es["pivot.title"], /idioma puente/i);
});

test("each page keeps one name for Speakers and QA", () => {
  for (const catalog of [en, es]) {
    assert.equal(catalog["speakers.title"], catalog["nav.speakers"]);
    assert.equal(catalog["qa.title"], catalog["nav.qa"]);
    assert.ok(catalog["hotkeys.navQa"].endsWith(catalog["nav.qa"]), catalog["hotkeys.navQa"]);
  }
  assert.equal(en["nav.qa"], "QA");
  assert.equal(es["nav.qa"], "Control de calidad");
  assert.equal(en["qa.run"], "Run validation", "the action keeps its name");
});

test("S31 wording keeps placeholders identical between languages", () => {
  const keys = enKeys.filter(key => /^(recovery|pivot|activity\.pivot|fastWorkflow|estimate|export|detail|fontPatch|settings\.field)\./.test(key)) as (keyof typeof en)[];
  for (const key of keys) assert.deepEqual(placeholderSet(es[key]), placeholderSet(en[key]), key);
});

test("Rule95 publishing strings have catalog and placeholder parity", () => {
  const keys = ["patch.publish.title", "patch.publish.rjCode", "patch.publish.noDetect", "patch.publish.gameVersion", "patch.publish.createEntry", "patch.publish.entryPath", "patch.publish.saveEntry", "patch.publish.entryFilter", "patch.publish.chooseEntry", "patch.publish.identity", "patch.publish.noCode", "patch.publish.commandHint", "patch.publish.copyFailed"] as const;
  for (const key of keys) {
    assert.ok(en[key], key);
    assert.ok(es[key], key);
    assert.deepEqual(es[key].match(/\{\w+\}/g)?.sort(), en[key].match(/\{\w+\}/g)?.sort(), key);
  }
});

test("one thing is counted in the singular", () => {
  const keys = ["memory.globalEntries", "memory.projectEntries", "memory.languagePairs", "translate.pending", "translate.toast.complete", "translate.toast.completeWithCost", "translate.toast.completeObservedCost",
    "export.scope.count", "queue.toast.itemIssues", "fastWorkflow.validationAdvisory"] as const;
  for (const locale of ["en", "es"] as const) {
    setLocale(locale);
    for (const key of keys) {
      const [one, two] = [1, 2].map(count => t(key, { count, name: "x", cost: "x" }));
      assert.notEqual(one.replace("1", "2"), two, `${locale}: ${key}`);
      assert.doesNotMatch(one, /strings|entries|pairs|issues|cadenas|entradas|pares|problemas|incidencias|textos/, `${locale}: ${key}`);
    }
  }
});

test("Spanish keeps one word for a backup and for a binary slot, and speaks to the user as usted", () => {
  for (const [key, value] of Object.entries(es) as [string, string][]) {
    // A font can still be "de respaldo": the one that another one falls back to.
    if (!/fuentes?/i.test(value)) assert.doesNotMatch(value, /respaldo/i, key);
    assert.doesNotMatch(value, /huecos? binarios?|\bdebas\b|\bActualiza explícitamente/i, key);
  }
});

test("a text too long for its place says what each mode does with it", () => {
  assert.match(en["detail.exceedsSlot"], /No translated copy can be created.*Direct injection skips this string/);
  assert.match(es["detail.exceedsSlot"], /No se podrá crear la copia traducida.*inyección directa omite esta cadena/);
});
