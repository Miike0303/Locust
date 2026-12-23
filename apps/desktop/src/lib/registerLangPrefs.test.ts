/**
 * Lightweight asserts (run: npx --yes tsx src/lib/registerLangPrefs.test.ts).
 */
import assert from "node:assert/strict";
import {
  loadRegLabelOverride,
  rememberRegLabelOverride,
  type StringStorage,
} from "./registerLangPrefs.ts";

function memStorage(): StringStorage & { data: Map<string, string> } {
  const data = new Map<string, string>();
  return {
    data,
    getItem(key) {
      return data.has(key) ? data.get(key)! : null;
    },
    setItem(key, value) {
      data.set(key, value);
    },
    removeItem(key) {
      data.delete(key);
    },
  };
}

const store = memStorage();
assert.equal(loadRegLabelOverride("es", store), "");
assert.equal(loadRegLabelOverride("es", null), "");

rememberRegLabelOverride("es", "  Español  ", store);
assert.equal(loadRegLabelOverride("es", store), "Español");
assert.equal(store.data.get("locust.inject.regLabel.es"), "Español");

rememberRegLabelOverride("pt-BR", "Português BR", store);
assert.equal(loadRegLabelOverride("pt-BR", store), "Português BR");
assert.equal(loadRegLabelOverride("es", store), "Español");

// Clear on empty / whitespace
rememberRegLabelOverride("es", "   ", store);
assert.equal(loadRegLabelOverride("es", store), "");
assert.equal(store.data.has("locust.inject.regLabel.es"), false);
assert.equal(loadRegLabelOverride("pt-BR", store), "Português BR");

// Older versions kept one label for every language: it is not known whose it was.
store.setItem("locust.inject.regLabel", "Français");
assert.equal(loadRegLabelOverride("es", store), "");

console.log("registerLangPrefs.test.ts: ok");
