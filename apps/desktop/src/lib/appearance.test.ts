/**
 * Lightweight asserts for appearance helpers
 * (run: npx --yes tsx src/lib/appearance.test.ts).
 */
import {
  applyAppearance,
  clampTableRowHeight,
  showSourceColumnEnabled,
  TABLE_ROW_HEIGHT_DEFAULT,
  TABLE_ROW_HEIGHT_MAX,
  TABLE_ROW_HEIGHT_MIN,
} from "./appearance.ts";

const assert = {
  equal(actual: unknown, expected: unknown, message?: string) {
    if (actual !== expected) throw new Error(message ?? `${actual} !== ${expected}`);
  },
};

assert.equal(clampTableRowHeight(undefined), TABLE_ROW_HEIGHT_DEFAULT);
assert.equal(clampTableRowHeight("36"), TABLE_ROW_HEIGHT_DEFAULT);
assert.equal(clampTableRowHeight(36), 36);
assert.equal(clampTableRowHeight(10), TABLE_ROW_HEIGHT_MIN);
assert.equal(clampTableRowHeight(200), TABLE_ROW_HEIGHT_MAX);
assert.equal(clampTableRowHeight(33.6), 34);

assert.equal(showSourceColumnEnabled(undefined), true);
assert.equal(showSourceColumnEnabled(true), true);
assert.equal(showSourceColumnEnabled(false), false);

// The System theme changes together with the system, a chosen theme does not.
const classes = new Set<string>();
const listeners = new Set<() => void>();
const media = {
  matches: false,
  addEventListener: (_type: string, listener: () => void) => { listeners.add(listener); },
  removeEventListener: (_type: string, listener: () => void) => { listeners.delete(listener); },
};
const systemTurns = (dark: boolean) => {
  media.matches = dark;
  for (const listener of [...listeners]) listener();
};
const root = {
  classList: {
    add: (name: string) => { classes.add(name); },
    remove: (...names: string[]) => { for (const name of names) classes.delete(name); },
  },
  style: { fontSize: "" },
};
Object.defineProperty(globalThis, "document", { configurable: true, value: { documentElement: root } });
Object.defineProperty(globalThis, "window", { configurable: true, value: { matchMedia: () => media } });
try {
  applyAppearance({ theme: "system" });
  assert.equal(classes.has("dark"), false);
  systemTurns(true);
  assert.equal(classes.has("dark"), true, "the system turned dark");
  systemTurns(false);
  assert.equal(classes.has("dark"), false, "the system turned light");
  applyAppearance({ theme: "system" });
  assert.equal(listeners.size, 1, "applied twice, followed once");
  applyAppearance({ theme: "light" });
  systemTurns(true);
  assert.equal(classes.has("dark"), false, "a chosen theme stays");
  applyAppearance({ theme: "dark" });
  systemTurns(false);
  assert.equal(classes.has("dark"), true, "a chosen theme stays");
  assert.equal(listeners.size, 0);
} finally {
  Reflect.deleteProperty(globalThis, "document");
  Reflect.deleteProperty(globalThis, "window");
}

console.log("appearance.test.ts: ok");
