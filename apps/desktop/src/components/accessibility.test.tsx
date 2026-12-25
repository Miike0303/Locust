import test from "node:test";
import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { createElement } from "react";
import { renderToStaticMarkup } from "react-dom/server";
import ConfirmDialog from "./ConfirmDialog";
import ProgressBar from "./ProgressBar";
import { setLocale } from "../lib/i18n";

const source = (path: string) => readFileSync(new URL(path, import.meta.url), "utf8");

test("a confirmation is read with its question and starts on Cancel", () => {
  setLocale("en");
  const html = renderToStaticMarkup(createElement(ConfirmDialog, {
    open: true, title: "Delete?", message: "It cannot be undone.", destructive: true, onConfirm() {}, onCancel() {},
  }));
  const id = /aria-describedby="([^"]+)"/.exec(html)?.[1];
  assert.ok(id, html);
  assert.ok(html.includes(`id="${id}"`) && html.indexOf(`id="${id}"`) < html.indexOf("It cannot be undone."));
  // The dialog focuses its first control when it is not told another one.
  assert.ok(html.indexOf(">Cancel<") < html.indexOf(">Confirm<"));
  assert.doesNotMatch(source("./ConfirmDialog.tsx"), /initialFocusRef/);
});

test("a progress bar tells its name and a whole percentage between 0 and 100", () => {
  for (const [percent, now] of [[41.7, 41], [140, 100], [-3, 0], [Number.NaN, 0]]) {
    const html = renderToStaticMarkup(createElement(ProgressBar, { label: "My game", percent, className: "h-2" }));
    assert.match(html, /role="progressbar"/);
    assert.match(html, /aria-label="My game"/);
    assert.match(html, new RegExp(`aria-valuemin="0" aria-valuemax="100" aria-valuenow="${now}"`));
    assert.match(html, new RegExp(`width:${now}%`));
  }
});

test("no bar of a running job is drawn without telling its progress", () => {
  for (const path of ["./TranslationModal.tsx", "./QueuePanel.tsx", "./BottomBar.tsx", "./UpdateChecker.tsx", "./patch/PatchApplyTab.tsx", "../pages/Review.tsx"]) {
    assert.match(source(path), /<ProgressBar/, path);
    assert.doesNotMatch(source(path), /width: `/, path);
  }
});

test("chosen buttons, results and labels are told, not only drawn", () => {
  assert.match(source("./PatchModal.tsx"), /aria-pressed=\{tab === id\}/);
  assert.match(source("./ActivityLog.tsx"), /aria-pressed=\{filter === f\}/);
  assert.match(source("../pages/Welcome.tsx"), /aria-pressed=\{selectedFormat === f\.id\}/);
  assert.match(source("../pages/Review.tsx"), /aria-live="polite"/);
  // An area is read when its text changes, so it is there before the result.
  for (const path of ["./TranslationModal.tsx", "../pages/settings/ProvidersSection.tsx", "../pages/settings/GrokSubCard.tsx"]) {
    assert.match(source(path), /role="status"[^>]*>\s*\{(healthResult|results\[p\.id\]|testResult) && /, path);
  }
  const inject = source("./InjectModal.tsx");
  for (const id of ["inject-output-folder", "inject-menu-label", "inject-register-label"]) {
    assert.equal(inject.split(`"${id}"`).length, 3, `${id}: the label and its field`);
  }
});

test("motion stops for people who ask their system for less of it", () => {
  assert.match(source("../index.css"), /@media \(prefers-reduced-motion: reduce\)/);
});
