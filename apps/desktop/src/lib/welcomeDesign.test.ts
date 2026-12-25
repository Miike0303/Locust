import assert from "node:assert/strict";
import { readFileSync } from "node:fs";
import { test } from "node:test";

// Cover conditional branches (including the format picker) without a browser.
const source = readFileSync(new URL("../pages/Welcome.tsx", import.meta.url), "utf8");

test("Welcome has no loose gray palette utilities", () => {
  const literals = source.match(/[\w:/-]*gray-[\w/.-]+/g) ?? [];
  assert.equal(literals.length, 0, `Welcome still uses loose grays: ${literals.slice(0, 5).join(", ")}`);
});

test("Welcome uses scalable type utilities instead of arbitrary pixel text sizes", () => {
  const literals = source.match(/text-\[\d+(?:\.\d+)?px\]/g) ?? [];
  assert.equal(literals.length, 0, `Welcome still uses pixel text sizes: ${literals.join(", ")}`);
});

for (const name of ["PatchModal", "InjectionRecoveryModal"]) {
  test(`Welcome lazy-loads ${name} instead of importing it on Home load`, () => {
    assert.doesNotMatch(source, new RegExp(`import\\s+${name}\\s+from`));
    assert.match(source, new RegExp(`const ${name} = lazy\\(\\(\\) => import\\("\\.\\./components/${name}"\\)\\)`));
  });
}

test("Welcome mounts its dialogs when they are first needed, preserving props and handlers", () => {
  assert.match(source, /\{showPatchModal !== null && \(\s*<Suspense fallback=\{null\}>\s*<PatchModal\s+open=\{showPatchModal\}\s+onClose=\{\(\) => setShowPatchModal\(false\)\}\s+allowPack=\{false\}\s*\/>\s*<\/Suspense>\s*\)\}/);
  assert.match(source, /\{recoveryPath !== null && \(\s*<Suspense fallback=\{null\}>\s*<InjectionRecoveryModal defaultGamePath=\{recoveryPath\} onClose=\{\(\) => setRecoveryPath\(null\)\} \/>\s*<\/Suspense>\s*\)\}/);
  assert.match(source, /onClick=\{\(\) => setShowPatchModal\(true\)\}/);
  assert.match(source, /setRecoveryPath\(path\)/);
  assert.match(source, /const interrupted = recoveryPathFromState\(location\.state\);\s+if \(!interrupted\) return;\s+setRecoveryPath\(interrupted\);/);
});

test("the HTML entry declares an SVG favicon instead of a missing favicon.ico", () => {
  const html = readFileSync(new URL("../../index.html", import.meta.url), "utf8");
  assert.match(html, /<link\b[^>]*rel="icon"[^>]*type="image\/svg\+xml"[^>]*href="data:image\/svg\+xml,[^"]+"/);
  assert.ok(html.includes("%23047857"), "icon uses the existing accent color");
});

test("Welcome centers its content with compact-height spacing and a minimal footer", () => {
  assert.match(source, /max-w-4xl mx-auto/);
  assert.match(source, /gap-8/);
  assert.match(source, /pt-16/);
  assert.match(source, /\[@media\(max-height:760px\)\]:pt-4/);
  assert.match(source, /<footer/);
  assert.doesNotMatch(source, /t\("welcome\.(recentCount|formatsAvailable)"/);
});

test("Welcome keeps recent progress beside the path on desktop and compacts short windows", () => {
  assert.match(source, /sm:flex-row sm:items-center/);
  assert.match(source, /sm:w-44/);
  assert.match(source, /\[@media\(max-height:760px\)\]:gap-4/);
  assert.match(source, /\[@media\(max-height:760px\)\]:py-1\.5/);
});
