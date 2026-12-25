import assert from "node:assert/strict";
import { registerHooks } from "node:module";
import { after, afterEach, beforeEach, test } from "node:test";
import { setLocale, t } from "../lib/i18n";
import { useEditorStore } from "../stores/editorStore";
import type { StringFilter } from "../lib/api";

// Exercise authored handlers/effects with controlled hooks, real store and fake timers.
const h = {
  slots: [] as any[], cursor: 0, effects: [] as (() => void)[], dirty: false,
  updates: [] as Partial<StringFilter>[], useEditorStore, t,
  facets: undefined as undefined | { file_paths: string[]; tags: string[] },
  useState(initial: any) {
    const index = h.cursor++, slots = h.slots;
    if (!(index in slots)) slots[index] = typeof initial === "function" ? initial() : initial;
    return [slots[index], (value: any) => {
      const next = typeof value === "function" ? value(slots[index]) : value;
      if (!Object.is(next, slots[index])) { slots[index] = next; h.dirty = true; }
    }];
  },
  useRef(initial: any) { return h.slots[h.cursor++] ??= { current: initial }; },
  useEffect(effect: () => void | (() => void), deps?: unknown[]) {
    const index = h.cursor++, previous = h.slots[index];
    if (previous && deps && deps.length === previous.deps?.length && deps.every((dep, i) => Object.is(dep, previous.deps[i]))) return;
    const slot = { deps, cleanup: undefined as void | (() => void) };
    h.slots[index] = slot;
    h.effects.push(() => { previous?.cleanup?.(); slot.cleanup = effect(); });
  },
};
(globalThis as any).__filterBar = h;
const hooks = registerHooks({
  resolve(specifier, context, nextResolve) {
    if (context.parentURL?.endsWith("/components/FilterBar.tsx")) {
      const stubs: Record<string, string> = {
        react: "export const useState=h.useState;export const useRef=h.useRef;export const useEffect=h.useEffect;",
        "../lib/i18n": "export const useT=()=>h.t;",
        "../stores/editorStore": "export const useEditorStore=selector=>selector?selector(h.useEditorStore.getState()):h.useEditorStore.getState();",
        "../stores/projectStore": "export const useProjectStore=selector=>selector({project:null});",
        "@tanstack/react-query": "export const useQuery=()=>({data:h.facets});",
      };
      if (stubs[specifier]) return { shortCircuit: true, url: `data:text/javascript,${encodeURIComponent("const h=globalThis.__filterBar;" + stubs[specifier])}` };
    }
    return nextResolve(specifier, context);
  },
});
const { default: FilterBar } = await import("./FilterBar");
const originalSetFilter = useEditorStore.getState().setFilter;
const unsubscribe = useEditorStore.subscribe(() => { h.dirty = true; });
let props = { total: 350, showing: 100 };
function nodes(node: any): any[] {
  if (!node || typeof node !== "object") return [];
  return Array.isArray(node) ? node.flatMap(nodes) : [node, ...nodes(node.props?.children)];
}
function render() {
  let tree: any[] = [];
  let passes = 0;
  do {
    assert.ok(++passes < 20, "render/effects settle");
    h.dirty = false; h.cursor = 0; h.effects = [];
    tree = nodes(FilterBar(props));
    h.effects.splice(0).forEach(effect => effect());
  } while (h.dirty);
  return tree;
}
function unmount() {
  h.slots.forEach(slot => slot?.cleanup?.());
  h.slots = []; h.effects = []; h.cursor = 0;
}
function search() { return render().find(node => node.type === "input" && "data-search-input" in node.props); }
function typeSearch(value: string) {
  search().props.onChange({ target: { value } });
  render();
}
test("the file filter takes the name that the table shows", () => {
  h.facets = { file_paths: ["data/Map001.json", "data/Map002.json", "a/intro.ks", "b/intro.ks"], tags: [] };
  const field = () => render().find(node => node.props?.id === "file-path-filter");
  for (const [typed, expected] of [
    ["map002.JSON", "data/Map002.json"], ["data/Map001.json", "data/Map001.json"],
    ["intro.ks", "intro.ks"], ["other.json", "other.json"],
  ]) {
    unmount();
    useEditorStore.setState({ filter: { limit: 100, offset: 0 } });
    field().props.onChange({ target: { value: typed } });
    field().props.onBlur();
    assert.equal(useEditorStore.getState().filter.file_path, expected, typed);
  }
  unmount();
  h.facets = undefined;
  useEditorStore.setState({ filter: { limit: 100, offset: 0 } });
});

function pageButton(direction: "previous" | "next") {
  const label = t(direction === "previous" ? "filter.previousPage" : "filter.nextPage");
  const button = render().find(node => node.type === "button" && node.props["aria-label"] === label);
  assert.ok(button, label);
  return button;
}
beforeEach(ctx => {
  assert.ok("mock" in ctx);
  ctx.mock.timers.enable({ apis: ["setTimeout"] });
  h.updates = []; props = { total: 350, showing: 100 }; setLocale("en");
  useEditorStore.setState({ filter: { limit: 100, offset: 200 }, setFilter(patch) {
    h.updates.push(patch);
    originalSetFilter(patch);
  } });
});
afterEach(() => { unmount(); useEditorStore.setState({ setFilter: originalSetFilter }); setLocale("en"); });
after(() => { unsubscribe(); hooks.deregister(); Reflect.deleteProperty(globalThis, "__filterBar"); });

for (const searchText of [undefined, "saved search"]) {
  test(`mount and remount retain offset 200 with ${searchText ? "stored" : "no"} search`, ctx => {
    useEditorStore.setState({ filter: { limit: 100, offset: 200, search: searchText } });
    for (let mount = 0; mount < 2; mount++) {
      assert.equal(search().props.value, searchText || "");
      ctx.mock.timers.tick(1000); render();
      assert.equal(useEditorStore.getState().filter.offset, 200);
      assert.deepEqual(h.updates, []);
      unmount();
    }
  });
}

test("leaving an unchanged File or Tag field keeps the page", () => {
  const field = (id: string) => render().find(node => node.type === "input" && node.props.id === id);
  for (const filter of [{}, { file_path: "story.json", tag: "quest" }]) {
    useEditorStore.setState({ filter: { limit: 100, offset: 200, ...filter } });
    for (const id of ["file-path-filter", "tag-filter"]) field(id).props.onBlur();
    assert.deepEqual(h.updates, []);
    assert.equal(useEditorStore.getState().filter.offset, 200);
  }
  field("tag-filter").props.onChange({ target: { value: "menu" } });
  field("tag-filter").props.onBlur();
  assert.deepEqual(h.updates, [{ tag: "menu", offset: 0 }]);
});

test("a changed search resets offset exactly once after 300 ms", ctx => {
  typeSearch("new search");
  ctx.mock.timers.tick(299); render();
  assert.equal(useEditorStore.getState().filter.offset, 200);
  assert.deepEqual(h.updates, []);
  ctx.mock.timers.tick(1); render();
  assert.deepEqual(h.updates, [{ search: "new search", offset: 0 }]);
  assert.equal(useEditorStore.getState().filter.offset, 0);
  ctx.mock.timers.tick(1000); render();
  assert.equal(h.updates.length, 1);
});

test("rapid typing restarts the debounce and sends only the latest search", ctx => {
  typeSearch("n"); ctx.mock.timers.tick(200);
  typeSearch("ne"); ctx.mock.timers.tick(200);
  typeSearch("new"); ctx.mock.timers.tick(299); render();
  assert.deepEqual(h.updates, []);
  ctx.mock.timers.tick(1); render();
  assert.deepEqual(h.updates, [{ search: "new", offset: 0 }]);
});

test("unmount cancels a pending search", ctx => {
  typeSearch("unsent"); ctx.mock.timers.tick(299);
  unmount(); ctx.mock.timers.tick(1000);
  assert.deepEqual(h.updates, []);
  assert.equal(useEditorStore.getState().filter.offset, 200);
});

test("typing back to the stored search cancels the pending change", ctx => {
  typeSearch("temporary"); ctx.mock.timers.tick(200);
  typeSearch(""); ctx.mock.timers.tick(1000); render();
  assert.deepEqual(h.updates, []);
  assert.equal(useEditorStore.getState().filter.offset, 200);
});

test("erasing an existing search commits undefined once after the debounce", ctx => {
  useEditorStore.setState({ filter: { limit: 100, offset: 200, search: "old" } });
  typeSearch(""); ctx.mock.timers.tick(300); render();
  assert.deepEqual(h.updates, [{ search: undefined, offset: 0 }]);
  ctx.mock.timers.tick(1000); render();
  assert.equal(h.updates.length, 1);
});

for (const externalSearch of [undefined, "external"]) {
  test(`external ${externalSearch ? "search" : "clear"} replaces pending input without a stale write`, ctx => {
    useEditorStore.setState({ filter: { limit: 100, offset: 200, search: "stored" } });
    typeSearch("stale draft"); ctx.mock.timers.tick(200);
    originalSetFilter({ search: externalSearch, offset: 100 });
    assert.equal(search().props.value, externalSearch || "");
    ctx.mock.timers.tick(1000); render();
    assert.deepEqual(h.updates, []);
    assert.equal(useEditorStore.getState().filter.offset, 100);
    typeSearch("fresh draft"); ctx.mock.timers.tick(300); render();
    assert.deepEqual(h.updates, [{ search: "fresh draft", offset: 0 }]);
  });
}

test("Clear cancels pending search and does not schedule a second filter update", ctx => {
  useEditorStore.setState({ filter: { limit: 100, offset: 200, search: "stored", status: "pending", file_path: "story.json" } });
  typeSearch("stale draft"); ctx.mock.timers.tick(200);
  render().find(node => node.type === "button" && Array.isArray(node.props.children) && node.props.children.includes(t("common.clear"))).props.onClick();
  render(); ctx.mock.timers.tick(1000); render();
  assert.deepEqual(h.updates, [{ status: undefined, search: undefined, file_path: undefined, tag: undefined, offset: 0 }]);
  assert.equal(search().props.value, "");
});

for (const locale of ["en", "es"] as const) {
  test(`${locale}: Previous remains enabled when the last filtered page empties`, ctx => {
    setLocale(locale);
    const filter = { limit: 100, offset: 100, status: "pending", search: "dialogue", file_path: "story.json", tag: "quest" };
    useEditorStore.setState({ filter }); props = { total: 101, showing: 1 }; render();
    props = { total: 100, showing: 0 };
    assert.equal(pageButton("previous").props.disabled, false);
    assert.equal(pageButton("next").props.disabled, true);
    pageButton("previous").props.onClick(); render(); ctx.mock.timers.tick(1000); render();
    assert.deepEqual(h.updates, [{ offset: 0 }]);
    assert.deepEqual(useEditorStore.getState().filter, { ...filter, offset: 0 });
  });
}

for (const total of [0, 100, 101]) {
  test(`Previous recovers to a valid page after total shrinks to ${total}`, () => {
    props = { total, showing: 0 };
    useEditorStore.setState({ filter: { limit: 100, offset: 400 } });
    assert.equal(pageButton("previous").props.disabled, false);
    assert.equal(pageButton("next").props.disabled, true);
    pageButton("previous").props.onClick(); render();
    assert.deepEqual(h.updates, [{ offset: total > 100 ? 100 : 0 }]);
  });
}

for (const limit of [undefined, 50]) {
  test(`normal pagination preserves boundaries with ${limit ? "custom" : "default"} page size`, () => {
    const pageSize = limit ?? 100;
    useEditorStore.setState({ filter: { limit, offset: 0 } });
    props = { total: pageSize * 2 + 1, showing: pageSize };
    assert.equal(pageButton("previous").props.disabled, true);
    assert.equal(pageButton("next").props.disabled, false);
    pageButton("next").props.onClick(); render();
    assert.equal(useEditorStore.getState().filter.offset, pageSize);
    assert.equal(pageButton("previous").props.disabled, false);
    assert.equal(pageButton("next").props.disabled, false);
    pageButton("next").props.onClick(); render();
    assert.equal(useEditorStore.getState().filter.offset, pageSize * 2);
    assert.equal(pageButton("next").props.disabled, true);
    pageButton("previous").props.onClick(); render();
    assert.equal(useEditorStore.getState().filter.offset, pageSize);
    pageButton("previous").props.onClick(); render();
    assert.equal(useEditorStore.getState().filter.offset, 0);
    assert.equal(pageButton("previous").props.disabled, true);
  });
}

test("a single first page has no pagination controls", () => {
  useEditorStore.setState({ filter: { limit: 100, offset: 0 } });
  for (const total of [0, 1, 100]) {
    props = { total, showing: total };
    const tree = render();
    assert.ok(!tree.some(node => node.props["aria-label"] === t("filter.previousPage") || node.props["aria-label"] === t("filter.nextPage")));
  }
});

function text(node: any): string {
  if (node == null || typeof node === "boolean") return "";
  if (typeof node !== "object") return String(node);
  return Array.isArray(node) ? node.map(text).join("") : text(node.props?.children);
}
const activeChip = () => render().find(node => node.props && "data-active-filter" in node.props);
for (const locale of ["en", "es"] as const) {
  test(`${locale}: active filters are named in a visible chip, including a pending-only filter`, () => {
    setLocale(locale);
    props = { total: 2, showing: 2 };
    useEditorStore.setState({ filter: { limit: 100, offset: 0, status: "pending" } });
    let chip = activeChip();
    assert.ok(chip, "the pending filter set after a stale-source open is named");
    const pendingOnly = t("filter.active", { filters: t("filter.pending") });
    assert.equal(text(chip), pendingOnly);
    assert.equal(chip.props.title, pendingOnly);
    useEditorStore.setState({ filter: { limit: 100, offset: 0, status: "error", search: "dialogue", file_path: "data/story.json", tag: "quest" } });
    chip = activeChip();
    const every = t("filter.active", { filters: [
      t("filter.error"), t("filter.activeSearch", { search: "dialogue" }),
      `${t("filter.file")}: data/story.json`, `${t("filter.tag")}: quest`,
    ].join(", ") });
    assert.equal(text(chip), every);
    assert.equal(chip.props.title, every);
    useEditorStore.setState({ filter: { limit: 100, offset: 0 } });
    assert.equal(activeChip(), undefined, "no chip without filters");
  });
}

test("the bar wraps only between the status/search row and one facet/count group", () => {
  useEditorStore.setState({ filter: { limit: 100, offset: 0, status: "pending", file_path: "story.json" } });
  props = { total: 350, showing: 100 };
  const tree = render(), root = tree[0];
  assert.match(root.props.className, /\bflex-wrap\b/);
  const direct = (node: any) => [node.props.children].flat(Infinity).filter(child => child && typeof child === "object");
  const statusGroup = tree.find(node => direct(node).some(child => child.props["aria-pressed"] !== undefined));
  assert.match(statusGroup.props.className, /\bshrink-0\b/, "status chips keep one row");
  assert.doesNotMatch(statusGroup.props.className, /\bflex-wrap\b/);
  const parts = [
    (node: any) => node.props?.id === "file-path-filter",
    (node: any) => node.props?.id === "tag-filter",
    (node: any) => node.props && "data-active-filter" in node.props,
    (node: any) => node.type === "button" && text(node).includes(t("common.clear")),
    (node: any) => node.type === "span" && text(node) === t("filter.results", { from: 1, to: 100, total: 350 }),
  ];
  const groups = tree.filter(node => node !== root && parts.every(part => nodes(node).some(part)));
  assert.equal(groups.length, 1, "file, tag, active filter, Clear and count wrap together");
  assert.match(groups[0].props.className, /\bflex-1\b/);
  assert.match(groups[0].props.className, /\bflex-wrap\b/);
  const count = tree.find(parts[4]);
  assert.match(count.props.className, /\bwhitespace-nowrap\b/);
  const countGroup = tree.find(node => direct(node).includes(count));
  assert.match(countGroup.props.className, /\bml-auto\b/, "the count stays at the right edge");
  assert.match(countGroup.props.className, /\bshrink-0\b/);
});
