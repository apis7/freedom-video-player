import { create } from "zustand";

/**
 * Which audio-replace snip is having its Source-offset / Crossfade slider
 * adjusted right now. The timeline draws a "ghost" for it: where the
 * replacement audio comes from + the crossfade shape. Kept out of the main
 * app store — it's purely transient UI.
 */
interface ArGhostState {
  snipId: string | null;
  show: (id: string) => void;
  /** Hide after a short linger so the user sees where they landed. */
  hideSoon: () => void;
}

let hideTimer: ReturnType<typeof setTimeout> | null = null;

export const useArGhost = create<ArGhostState>((set) => ({
  snipId: null,
  show: (id) => {
    if (hideTimer) clearTimeout(hideTimer);
    hideTimer = null;
    set({ snipId: id });
  },
  hideSoon: () => {
    if (hideTimer) clearTimeout(hideTimer);
    hideTimer = setTimeout(() => set({ snipId: null }), 900);
  },
}));
