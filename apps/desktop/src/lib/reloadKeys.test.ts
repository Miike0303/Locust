import assert from "node:assert/strict";
import { test } from "node:test";
import { blockReloadKeys } from "./reloadKeys";

type Handler = (event: KeyboardEvent) => void;

function press(handler: Handler, init: Partial<KeyboardEvent>): boolean {
  let prevented = false;
  handler({
    key: "", code: "", ctrlKey: false, metaKey: false, shiftKey: false, altKey: false,
    preventDefault() { prevented = true; }, ...init,
  } as KeyboardEvent);
  return prevented;
}

test("the keys that load a page again do nothing, and every other key is left alone", () => {
  const handlers = new Set<Handler>();
  const target = {
    addEventListener: (_type: string, handler: Handler) => { handlers.add(handler); },
    removeEventListener: (_type: string, handler: Handler) => { handlers.delete(handler); },
  } as unknown as Window;
  const stop = blockReloadKeys(target);
  const [handler] = handlers;
  assert.equal(press(handler, { key: "F5", code: "F5" }), true);
  assert.equal(press(handler, { key: "F5", code: "F5", ctrlKey: true }), true);
  assert.equal(press(handler, { key: "r", code: "KeyR", ctrlKey: true }), true);
  assert.equal(press(handler, { key: "R", code: "KeyR", ctrlKey: true, shiftKey: true }), true);
  assert.equal(press(handler, { key: "r", code: "KeyR", metaKey: true }), true);
  assert.equal(press(handler, { key: "к", code: "KeyR", ctrlKey: true }), true, "Russian layout");
  assert.equal(press(handler, { key: "r", code: "KeyR" }), false);
  assert.equal(press(handler, { key: "f", code: "KeyF", ctrlKey: true }), false);
  assert.equal(press(handler, { key: "®", code: "KeyR", ctrlKey: true, altKey: true }), false, "AltGr types a character");
  stop();
  assert.equal(handlers.size, 0);
});
