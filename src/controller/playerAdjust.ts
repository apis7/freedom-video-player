import { useAppStore } from "../state/appStore";
import { playback } from "../ipc";
import { saveBookmarks } from "../utils/bookmarks";
import { rememberSubDelay } from "../utils/addSubtitleFlow";
import type { Bookmark } from "../state/types";

/**
 * Player-mode playback adjustments (VLC / MPC-HC parity). Each function is
 * the single source of truth invoked by both the hotkey layer and the menu
 * bar, so the two never drift. All of them update the Zustand store and push
 * the change to libmpv, and most surface a brief toast so the user sees the
 * new value (VLC's OSD equivalent).
 */

function toast(msg: string) {
  useAppStore.getState().showToast(msg, "info", 1400);
}

const SUB_DELAY_STEP_MS = 50;
const AUDIO_DELAY_STEP_MS = 50;

export function adjustSubDelay(deltaMs: number) {
  const next = useAppStore.getState().subDelayMs + deltaMs;
  useAppStore.setState({ subDelayMs: next });
  void playback.setSubDelay(next / 1000).catch(() => {});
  // Remembered per video, re-applied whenever it opens (Player + Creator).
  const file = useAppStore.getState().currentFile;
  if (file) rememberSubDelay(file, next);
  toast(`Subtitle delay ${next >= 0 ? "+" : ""}${next} ms`);
}
export const subDelayEarlier = () => adjustSubDelay(-SUB_DELAY_STEP_MS);
export const subDelayLater = () => adjustSubDelay(SUB_DELAY_STEP_MS);

export function adjustAudioDelay(deltaMs: number) {
  const next = useAppStore.getState().audioDelayMs + deltaMs;
  useAppStore.setState({ audioDelayMs: next });
  void playback.setAudioDelay(next / 1000).catch(() => {});
  toast(`Audio delay ${next >= 0 ? "+" : ""}${next} ms`);
}
export const audioDelayEarlier = () => adjustAudioDelay(-AUDIO_DELAY_STEP_MS);
export const audioDelayLater = () => adjustAudioDelay(AUDIO_DELAY_STEP_MS);

export function rotate(deltaDeg: number) {
  const next = ((useAppStore.getState().videoRotate + deltaDeg) % 360 + 360) % 360;
  useAppStore.setState({ videoRotate: next });
  void playback.setVideoRotate(next).catch(() => {});
  toast(`Rotation ${next}°`);
}

export type EqKind = "brightness" | "contrast" | "gamma" | "saturation";
export function setColorEq(kind: EqKind, value: number) {
  const v = Math.max(-100, Math.min(100, Math.round(value)));
  const eq = { ...useAppStore.getState().colorEq, [kind]: v };
  useAppStore.setState({ colorEq: eq });
  void playback.setVideoEq(kind, v).catch(() => {});
}
export function resetColorEq() {
  const eq = { brightness: 0, contrast: 0, gamma: 0, saturation: 0 };
  useAppStore.setState({ colorEq: eq });
  (Object.keys(eq) as EqKind[]).forEach((k) => void playback.setVideoEq(k, 0).catch(() => {}));
  toast("Colour reset");
}

export function adjustSubScale(delta: number) {
  const next = Math.max(0.4, Math.min(3, +(useAppStore.getState().subScale + delta).toFixed(2)));
  useAppStore.setState({ subScale: next });
  void playback.setSubScale(next).catch(() => {});
  toast(`Subtitle size ${Math.round(next * 100)}%`);
}

export function adjustSubPos(delta: number) {
  const next = Math.max(0, Math.min(150, useAppStore.getState().subPos + delta));
  useAppStore.setState({ subPos: next });
  void playback.setSubPos(next).catch(() => {});
  toast(`Subtitle position ${next}`);
}

export function toggleNightMode() {
  const next = !useAppStore.getState().nightMode;
  useAppStore.setState({ nightMode: next });
  void playback.setNightMode(next).catch(() => {});
  toast(next ? "Night mode ON — audio levelled" : "Night mode OFF");
}

export function toggleOsd() {
  const next = !useAppStore.getState().osdVisible;
  useAppStore.setState({ osdVisible: next });
}

// ── Bookmarks ──

function persistBookmarks(bookmarks: Bookmark[]) {
  const file = useAppStore.getState().currentFile;
  if (file) saveBookmarks(file, bookmarks);
}

export function addBookmarkAtPlayhead() {
  const st = useAppStore.getState();
  if (!st.currentFile) return;
  const ms = Math.round(st.position * 1000);
  // A pseudo-random-free unique id (no Date.now dependency issues): position
  // + count is unique enough for per-file bookmarks.
  const id = `bm-${ms}-${st.bookmarks.length}`;
  const label = fmtTime(ms);
  const bookmarks = [...st.bookmarks, { id, ms, label }].sort((a, b) => a.ms - b.ms);
  useAppStore.setState({ bookmarks });
  persistBookmarks(bookmarks);
  toast(`Bookmark added @ ${label}`);
}

export function jumpBookmark(id: string) {
  const bm = useAppStore.getState().bookmarks.find((b) => b.id === id);
  if (bm) void playback.seek(bm.ms / 1000).catch(() => {});
}

export function removeBookmark(id: string) {
  const bookmarks = useAppStore.getState().bookmarks.filter((b) => b.id !== id);
  useAppStore.setState({ bookmarks });
  persistBookmarks(bookmarks);
}

export function clearBookmarks() {
  useAppStore.setState({ bookmarks: [] });
  persistBookmarks([]);
  toast("Bookmarks cleared");
}

// ── Chapters ──

export function chapterSeek(delta: number) {
  void playback.chapterSeek(delta).catch(() => {});
}

// ── Queue: shuffle / repeat ──

export function toggleShuffle() {
  const next = !useAppStore.getState().shuffle;
  useAppStore.setState({ shuffle: next });
  toast(next ? "Shuffle ON" : "Shuffle OFF");
}

export function cycleRepeat() {
  const order = ["off", "all", "one"] as const;
  const cur = useAppStore.getState().repeatMode;
  const next = order[(order.indexOf(cur) + 1) % order.length]!;
  useAppStore.setState({ repeatMode: next });
  toast(
    next === "off"
      ? "Repeat off"
      : next === "one"
        ? "Repeat one"
        : "Repeat all",
  );
}

/** mm:ss (or h:mm:ss) formatter for bookmark labels + OSD. */
export function fmtTime(ms: number): string {
  const total = Math.max(0, Math.round(ms / 1000));
  const h = Math.floor(total / 3600);
  const m = Math.floor((total % 3600) / 60);
  const s = total % 60;
  const mm = String(m).padStart(h > 0 ? 2 : 1, "0");
  const ss = String(s).padStart(2, "0");
  return h > 0 ? `${h}:${mm}:${ss}` : `${mm}:${ss}`;
}
