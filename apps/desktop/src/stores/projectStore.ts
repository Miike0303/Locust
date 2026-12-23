import { create } from "zustand";
import type { ProjectInfo, ProjectStats } from "../lib/api";
import { draftProjectKey } from "../lib/projectScope";
import { useEditorStore } from "./editorStore";

interface ProjectStore {
  confirmedOpenProjectKey: string | null;
  projectTransitionInProgress: boolean;
  beginProjectTransition: () => void;
  project: ProjectInfo | null;
  stats: ProjectStats | null;
  setProject: (p: ProjectInfo) => void;
  setStats: (s: ProjectStats) => void;
  clearProject: () => void;
}

export const useProjectStore = create<ProjectStore>((set, get) => ({
  confirmedOpenProjectKey: null,
  projectTransitionInProgress: false,
  beginProjectTransition: () => set({ projectTransitionInProgress: true }),
  project: null,
  stats: null,
  setProject: (project) => {
    const key = draftProjectKey(project);
    // Filters, the selected row and the review list name rows of one project.
    if (key !== get().confirmedOpenProjectKey) useEditorStore.getState().resetView();
    set({ project, confirmedOpenProjectKey: key, projectTransitionInProgress: false });
  },
  setStats: (stats) => set({ stats }),
  clearProject: () => set({ project: null, stats: null, confirmedOpenProjectKey: null, projectTransitionInProgress: false }),
}));
