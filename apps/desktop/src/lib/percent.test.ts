import assert from "node:assert/strict";
import { test } from "node:test";
import { wholePercent } from "./percent.ts";

test("100% means that nothing is left", () => {
  for (const [done, total, expected] of [
    [0, 0, 0], [0, 5, 0], [199, 200, 99], [99_999, 100_000, 99], [200, 200, 100],
    // Without rounding errors: 29 / 100 * 100 is a little less than 29.
    [29, 100, 29], [57, 100, 57], [1, 3, 33], [2, 3, 66],
    // More than the total, for example while rows are added.
    [7, 5, 100],
  ] as const) assert.equal(wholePercent(done, total), expected, `${done} of ${total}`);
});
