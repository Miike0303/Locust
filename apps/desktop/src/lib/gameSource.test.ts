import assert from "node:assert/strict";
import { test } from "node:test";
import { projectIsFile } from "./gameSource";

test("a project opened from a file is told from one opened from a folder", () => {
  for (const [path, format_id, expected] of [
    ["C:\\Games\\story.html", "html", true],
    ["/games/Story.HTM", "sugarcube", true],
    ["/games/game.pck", "godot-dialogic", true],
    ["/games/renamed", "godot-dialogic", true],
    ["/games/Story.locust.db", "renpy", true],
    ["/games/Story", "html", false],
    ["/games/story.html/", "html", false],
    ["/games/Ver1.5", "renpy", false],
  ] as const) {
    assert.equal(projectIsFile({ path, format_id }), expected, path);
  }
  assert.equal(projectIsFile(undefined), false);
});
