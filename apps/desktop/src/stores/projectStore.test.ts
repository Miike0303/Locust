/** Editor state names rows and files of one project: it must not follow the user into another. */
import assert from "node:assert/strict";
import { beforeEach, test } from "node:test";
import type { ProjectInfo } from "../lib/api.ts";
import { useEditorStore } from "./editorStore.ts";
import { useProjectStore } from "./projectStore.ts";

const project = (name: string): ProjectInfo => ({
  path: `/games/${name}`,
  format_id: "renpy",
  name,
  supported_modes: ["replace"],
  database_path: `/games/${name}.locust.db`,
});

beforeEach(() => {
  useProjectStore.getState().clearProject();
  useProjectStore.getState().setProject(project("a"));
  useEditorStore.getState().setFilter({ search: "sword", file_path: "a.rpy", offset: 200 });
  useEditorStore.getState().startValidationWorklist(["a1", "a2"]);
  useEditorStore.getState().setJob("job");
});

test("opening another project clears the filters, the selected row and the review list", () => {
  useProjectStore.getState().setProject(project("b"));
  const state = useEditorStore.getState();
  assert.deepEqual(state.filter, { limit: 100, offset: 0 });
  assert.equal(state.selectedEntryId, null);
  assert.equal(state.validationWorklist, null);
  assert.equal(state.validationWorklistIndex, 0);
  assert.equal(state.jobId, "job", "a running job is not part of the view");
});

test("opening the same project again keeps the view", () => {
  useProjectStore.getState().setProject({ ...project("a"), persistence_warning: "read-only" });
  const state = useEditorStore.getState();
  assert.equal(state.filter.search, "sword");
  assert.equal(state.selectedEntryId, "a1");
  assert.deepEqual(state.validationWorklist, ["a1", "a2"]);
});
