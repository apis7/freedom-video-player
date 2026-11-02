import { useAppStore } from "../state/appStore";
import { playback } from "../ipc";
import { markUserNavigation } from "./navGuard";
import type { Snip } from "../ipc/types";

/**
 * Select a snip, make sure it's VISIBLE on the timeline (scroll / zoom the
 * view to it if it's off-screen), move the playhead to its start and say
 * so. Used by "Jump to first uncategorized", Ctrl+Tab and { / }.
 *
 * Before this, jumps only selected + seeked: when the timeline was zoomed
 * into another part of the movie the selected snip stayed off-screen, and
 * a seek that failed (e.g. network drive hiccup) left no visible change —
 * "nothing happens".
 */
export function jumpToSnip(snip: Snip, message?: string): void {
  const st = useAppStore.getState();
  st.selectSnip(snip.id);

  const view = st.timelineView;
  const span = view.endMs - view.startMs;
  const len = snip.end_ms - snip.start_ms;
  const totalMs = Math.max(0, st.duration * 1000);
  const visible = snip.start_ms >= view.startMs && snip.end_ms <= view.endMs;
  if (!visible || span <= 0) {
    // Keep the current zoom if the snip fits comfortably, else widen.
    const newSpan = Math.max(span > 0 ? span : 60_000, len * 3);
    let start = snip.start_ms - newSpan * 0.25;
    if (totalMs > 0) start = Math.min(start, totalMs - newSpan);
    start = Math.max(0, start);
    st.setTimelineView({ startMs: start, endMs: start + newSpan });
  }

  markUserNavigation();
  playback.seek(snip.start_ms / 1000).catch((e) => {
    st.showToast(`Couldn't move the playhead there: ${e}`, "warn", 4000);
  });

  if (message) st.showToast(message, "info", 3500);
}

export const fmtClock = (ms: number): string => {
  const t = Math.max(0, Math.floor(ms / 1000));
  const h = Math.floor(t / 3600);
  const m = Math.floor((t % 3600) / 60);
  const s = t % 60;
  return h > 0 ? `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}` : `${m}:${String(s).padStart(2, "0")}`;
};
