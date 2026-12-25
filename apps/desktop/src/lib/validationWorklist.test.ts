/**
 * Run: npx --yes tsx src/lib/validationWorklist.test.ts
 */
import assert from "node:assert/strict";
import {
	canStartValidationWorklist,
	issueWalk,
	stepWorklistIndex,
	uniqueIssueEntryIds,
} from "./validationWorklist.ts";

assert.deepEqual(uniqueIssueEntryIds([]), []);
assert.deepEqual(
	uniqueIssueEntryIds([
		{ entry_id: "a" },
		{ entry_id: "b" },
		{ entry_id: "a" },
		{ entry_id: "c" },
	]),
	["a", "b", "c"],
);
// Negative: empty id must not invent a slot or collapse the list.
assert.deepEqual(
	uniqueIssueEntryIds([{ entry_id: "" }, { entry_id: "x" }, { entry_id: "" }]),
	["x"],
);

assert.equal(stepWorklistIndex(0, 3, 1), 1);
// The walk goes through the rows that still need work, from the chosen one.
const rows = ["a", "b", "a", "c", "d", "e"].map((entry_id, id) => ({
	id, entry_id, ignored: id === 3, solved: id === 4, source: entry_id === "e" ? null : entry_id,
}));
assert.deepEqual(issueWalk(rows, rows[1]), { ids: ["a", "b"], index: 1 });
assert.deepEqual(issueWalk(rows, rows[2]), { ids: ["a", "b"], index: 0 });
// The chosen row is always part of it.
assert.deepEqual(issueWalk(rows, rows[3]), { ids: ["a", "b", "c"], index: 2 });
assert.equal(stepWorklistIndex(2, 3, 1), 2);
assert.equal(stepWorklistIndex(1, 3, -1), 0);
assert.equal(stepWorklistIndex(0, 3, -1), 0);
assert.equal(stepWorklistIndex(5, 0, 1), 0);

assert.equal(canStartValidationWorklist(0), false);
assert.equal(canStartValidationWorklist(1), true);
// Negative: forcing a zero-issue start would strand the Editor banner.
assert.equal(canStartValidationWorklist(0), false);

console.log("validationWorklist.test.ts: ok");
