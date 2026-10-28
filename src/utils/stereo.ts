import { invoke } from "@tauri-apps/api/core";
import { useAppStore } from "../state/appStore";

/** Frame layout of a stereo 3D file (same values the backend/library use). */
export type StereoLayout = "sbs_half" | "sbs_full" | "ou_half" | "ou_full" | "none";
/** How to show a 3D file. */
export type StereoMode = "anaglyph" | "2d" | "passthrough" | "interleaved";

export const STEREO_MODES: { value: StereoMode; label: string; help: string }[] = [
  { value: "anaglyph", label: "Red/cyan (anaglyph)", help: "Depth with red/cyan glasses, any screen" },
  { value: "2d", label: "2D (one eye)", help: "Normal flat picture, no glasses" },
  { value: "passthrough", label: "Side-by-side (3D TV)", help: "Leave as-is for a 3D TV/projector" },
  { value: "interleaved", label: "Row-interleaved", help: "Passive (polarized) 3D monitors" },
];

export const STEREO_LAYOUTS: { value: StereoLayout; label: string }[] = [
  { value: "sbs_half", label: "Side-by-side (half)" },
  { value: "sbs_full", label: "Side-by-side (full)" },
  { value: "ou_half", label: "Over-under (half)" },
  { value: "ou_full", label: "Over-under (full)" },
  { value: "none", label: "Not 3D" },
];

const DEFAULT_MODE_KEY = "fvp.stereo.defaultMode";
const PER_FILE_KEY = "fvp.stereo.perFileMode.v1";
const PER_FILE_MAX = 300;

export function getDefaultStereoMode(): StereoMode {
  const v = localStorage.getItem(DEFAULT_MODE_KEY) as StereoMode | null;
  return v && STEREO_MODES.some((m) => m.value === v) ? v : "anaglyph";
}
export function setDefaultStereoMode(m: StereoMode) {
  localStorage.setItem(DEFAULT_MODE_KEY, m);
}

function readPerFile(): Record<string, StereoMode> {
  try {
    return JSON.parse(localStorage.getItem(PER_FILE_KEY) || "{}");
  } catch {
    return {};
  }
}
function rememberMode(path: string, mode: StereoMode) {
  const all = readPerFile();
  delete all[path];
  all[path] = mode; // re-insert → newest last
  const keys = Object.keys(all);
  for (const k of keys.slice(0, Math.max(0, keys.length - PER_FILE_MAX))) delete all[k];
  try {
    localStorage.setItem(PER_FILE_KEY, JSON.stringify(all));
  } catch {}
}

/** Current file's 3D state — read by the Video menu when it opens. */
export const stereoState: { path: string | null; layout: StereoLayout; mode: StereoMode } = {
  path: null,
  layout: "none",
  mode: "anaglyph",
};

async function apply(layout: StereoLayout, mode: StereoMode) {
  await invoke("set_stereo_mode", { layout, mode });
}

/**
 * Called on every file open. Clears any filter left from the previous
 * file first, then detects (library answer → filename → metadata →
 * picture check) and applies the remembered or default mode.
 */
export async function applyStereoForFile(path: string): Promise<void> {
  stereoState.path = path;
  stereoState.layout = "none";
  try {
    await apply("none", "passthrough");
  } catch {}
  let layout: StereoLayout = "none";
  let source = "";
  try {
    const r = await invoke<{ layout: StereoLayout; source: string }>("detect_stereo", { path });
    layout = r.layout;
    source = r.source;
  } catch (e) {
    console.warn("detect_stereo failed:", e);
    return;
  }
  // The user may have opened another file while detection ran.
  if (useAppStore.getState().currentFile !== path) return;
  stereoState.layout = layout;
  if (layout === "none") return;
  const mode = readPerFile()[path] ?? getDefaultStereoMode();
  stereoState.mode = mode;
  try {
    await apply(layout, mode);
    const label = STEREO_MODES.find((m) => m.value === mode)?.label ?? mode;
    useAppStore
      .getState()
      .showToast(`3D detected (${source}) — showing ${label}. Video → 3D or press D to change.`, "info", 4000);
  } catch (e) {
    useAppStore.getState().showToast(`3D filter failed: ${e}`, "error");
  }
}

/** Switch the current file's viewing mode (menu / hotkey). */
export async function setStereoMode(mode: StereoMode) {
  if (!stereoState.path || stereoState.layout === "none") return;
  stereoState.mode = mode;
  rememberMode(stereoState.path, mode);
  try {
    await apply(stereoState.layout, mode);
    const label = STEREO_MODES.find((m) => m.value === mode)?.label ?? mode;
    useAppStore.getState().showToast(`3D: ${label}`, "info", 1500);
  } catch (e) {
    useAppStore.getState().showToast(`3D filter failed: ${e}`, "error");
  }
}

/** D hotkey: cycle through the viewing modes. */
export function cycleStereoMode() {
  if (stereoState.layout === "none") {
    useAppStore.getState().showToast("This video isn't 3D (Video → 3D → Layout to override).", "info", 2500);
    return;
  }
  const i = STEREO_MODES.findIndex((m) => m.value === stereoState.mode);
  void setStereoMode(STEREO_MODES[(i + 1) % STEREO_MODES.length]!.value);
}

/** Manual layout override (detection got it wrong). Saved to the library. */
export async function setStereoLayout(layout: StereoLayout) {
  const path = stereoState.path;
  if (!path) return;
  stereoState.layout = layout;
  try {
    await invoke("set_stereo_layout_for_path", { path, layout });
  } catch {}
  if (layout === "none") {
    await apply("none", "passthrough").catch(() => {});
    useAppStore.getState().showToast("Marked as not 3D.", "info", 1500);
    return;
  }
  const mode = readPerFile()[path] ?? getDefaultStereoMode();
  stereoState.mode = mode;
  await apply(layout, mode).catch((e) =>
    useAppStore.getState().showToast(`3D filter failed: ${e}`, "error"),
  );
}
