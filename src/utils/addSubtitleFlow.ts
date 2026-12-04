import { open } from "@tauri-apps/plugin-dialog";
import { useAppStore } from "../state/appStore";
import { playback, subtitlesIpc } from "../ipc";
import { isCleanSubtitlePath } from "../ipc/subtitles";

const SUBTITLE_EXTENSIONS = ["srt", "vtt", "ass", "ssa", "sub", "txt"];

/** Strip the trailing filename + separator from a path. Falls back
 *  to `undefined` when the input is null / empty / has no separator
 *  — Tauri's dialog API treats `undefined` defaultPath as "use the
 *  OS default", which is the desired behavior in that edge case. */
export function parentDirOf(path: string | null): string | undefined {
  if (!path) return undefined;
  const lastSep = Math.max(path.lastIndexOf("\\"), path.lastIndexOf("/"));
  if (lastSep <= 0) return undefined;
  return path.slice(0, lastSep);
}

/** Open the file picker filtered to subtitle formats; load whatever the user
 *  chooses via libmpv's sub-add command. Surfaces success/failure via toast. */
export async function addSubtitleFlow(): Promise<void> {
  if (!useAppStore.getState().currentFile) {
    useAppStore.getState().showToast(
      "Open a video first — then add a subtitle file for it.",
      "warn",
      6000,
    );
    return;
  }
  const picked = await open({
    multiple: false,
    // Default the picker to the video's own directory so the user
    // doesn't have to navigate every time they pick a sub file.
    defaultPath: parentDirOf(useAppStore.getState().currentFile),
    filters: [
      { name: "Subtitles", extensions: SUBTITLE_EXTENSIONS },
      { name: "All files", extensions: ["*"] },
    ],
  });
  if (typeof picked !== "string" || picked.length === 0) return;

  try {
    await subtitlesIpc.add(picked);
    rememberSubtitle(useAppStore.getState().currentFile!, picked);
    const filename = picked.split(/[\\/]/).pop() ?? picked;
    useAppStore
      .getState()
      .showToast(`Added subtitle: ${filename}`, "info", 4000);
    await refreshSubtitleTracks();
    // Parse the file's entries so the Profile Creator's Subs row can render them.
    try {
      const entries = await subtitlesIpc.parseFile(picked);
      useAppStore.setState({ subtitleEntries: entries });
      entriesFrom = { video: useAppStore.getState().currentFile ?? "", src: picked };
    } catch (err) {
      // Playback can still show them (mpv reads more formats), but the
      // Subs row and AutoSnip need the parsed lines — say so, don't hide it.
      console.error("[subs] parse failed:", err);
      useAppStore
        .getState()
        .showToast(
          `The subtitles play, but FVP couldn't read their text (AutoSnip and the Subs row need it):
${err}`,
          "error",
          9000,
        );
    }
  } catch (err) {
    useAppStore
      .getState()
      .showToast(`Failed to add subtitle:\n${err}`, "error", 8000);
  }
}

/** Re-query libmpv for the current subtitle track list + visibility flag.
 *  Also refreshes audio + video track lists + deinterlace state (Track menus
 *  read from the same store fields).
 *  If the currently-selected sub track is EMBEDDED, spawn a background
 *  extraction to populate subtitleEntries. */
export async function refreshSubtitleTracks(): Promise<void> {
  try {
    const [tracks, visible] = await Promise.all([
      subtitlesIpc.tracks(),
      subtitlesIpc.getVisibility(),
    ]);
    useAppStore.setState({ subtitleTracks: tracks, subtitleVisible: visible });

    const selected = tracks.find((t) => t.selected);
    // The cleaned copy (Clean subtitles) is shown in place of the source
    // track; the timeline / AutoSnip keep the source's real text.
    if (selected && !isCleanSubtitlePath(selected.external_filename)) {
      if (selected.external && selected.external_filename) {
        // mpv autoloaded an external .srt next to the video — parse it
        // so the Creator subs row gets cue blocks. Without this, the
        // movie plays with subs but the Creator timeline shows
        // "No subtitles loaded" and autosnip / Search-and-Flag have
        // nothing to scan.
        await parseAndStoreExternal(selected.external_filename);
      } else if (!selected.external) {
        await extractAndStoreEmbedded(selected.id);
      }
    }
  } catch {
    useAppStore.setState({ subtitleTracks: [] });
  }
  void refreshTracks();
}

/** Refresh audio + video track lists, audio device list, and deinterlace
 *  state — kept separate so menus can refresh them after track-set calls
 *  without re-extracting subs. */
export async function refreshTracks(): Promise<void> {
  try {
    const { tracksIpc } = await import("../ipc");
    const [audio, video, devices, deint] = await Promise.all([
      tracksIpc.audio(),
      tracksIpc.video(),
      tracksIpc.audioDevices(),
      tracksIpc.getDeinterlace(),
    ]);
    useAppStore.setState({
      audioTracks: audio,
      videoTracks: video,
      audioDevices: devices,
      deinterlaceOn: deint,
    });
  } catch {
    // No file or libmpv not ready.
  }
}

/** Parse an autoloaded external sub file and store its entries.
 *  Idempotent — skips when subtitleEntries is already populated
 *  (avoids re-parsing on every refreshSubtitleTracks call). */
async function parseAndStoreExternal(path: string): Promise<void> {
  const videoPath = useAppStore.getState().currentFile;
  if (!videoPath) return;
  if (entriesAreFrom(videoPath, path)) return;
  try {
    const entries = await subtitlesIpc.parseFile(path);
    // Guard against the file having changed during the async parse.
    if (useAppStore.getState().currentFile !== videoPath) return;
    useAppStore.setState({ subtitleEntries: entries });
    entriesFrom = { video: videoPath, src: path };
  } catch {
    // Non-fatal — entries just won't show on the timeline.
  }
}

/** Spawn a backend extraction for the named embedded sub track, then store
 *  the resulting entries. Sets `extractingSubtitles` true while running so
 *  the Subs row shows a pulsing indicator (visible feedback that something's
 *  happening). Toast-driven progress for the macro updates. */
async function extractAndStoreEmbedded(trackId: number): Promise<void> {
  const videoPath = useAppStore.getState().currentFile;
  if (!videoPath) return;
  if (entriesAreFrom(videoPath, `embedded:${trackId}`)) return;
  if (useAppStore.getState().extractingSubtitles) return; // already running

  const showToast = useAppStore.getState().showToast;
  useAppStore.setState({ extractingSubtitles: true });
  showToast(
    "Extracting embedded subtitles… (this can take a few seconds for long videos)",
    "info",
    6000,
  );
  try {
    const entries = await subtitlesIpc.extractEmbedded(videoPath, trackId);
    if (useAppStore.getState().currentFile !== videoPath) return;
    useAppStore.setState({ subtitleEntries: entries });
    entriesFrom = { video: videoPath, src: `embedded:${trackId}` };
    if (entries.length > 0) {
      showToast(
        `Loaded ${entries.length} subtitle entries from embedded track ${trackId}.`,
        "info",
        4000,
      );
    } else {
      showToast(
        "Embedded subtitle track is empty (or scan returned nothing).",
        "warn",
        5000,
      );
    }
  } catch (err) {
    showToast(`Embedded subtitle extraction failed: ${err}`, "error", 8000);
  } finally {
    useAppStore.setState({ extractingSubtitles: false });
  }
}

// ── Which subtitles the timeline entries came from ─────────────────────
//
// The Creator timeline / AutoSnip read `subtitleEntries`. They used to be
// parsed only when EMPTY, so switching to another subtitle track left the
// timeline showing the OLD file's lines. Track the source and re-parse
// whenever the selected track changes.
let entriesFrom: { video: string; src: string } | null = null;
function entriesAreFrom(video: string, src: string): boolean {
  return (
    !!entriesFrom &&
    entriesFrom.video === video &&
    entriesFrom.src === src &&
    useAppStore.getState().subtitleEntries.length > 0
  );
}

/** Where the loaded timeline entries came from: an external file path,
 *  "embedded:<trackId>", or null when nothing is loaded. */
export function subtitleEntriesSource(): string | null {
  const video = useAppStore.getState().currentFile;
  return entriesFrom && entriesFrom.video === video ? entriesFrom.src : null;
}
/** Record that the timeline entries now come from `src` (after the
 *  subtitle editor saves its own file). */
export function setSubtitleEntriesSource(video: string, src: string): void {
  entriesFrom = { video, src };
}

// ── Remembered subtitle sync (delay) per video ─────────────────────────

const DELAY_KEY = "fvp.subDelay.v1";
function readDelays(): Record<string, number> {
  try {
    return JSON.parse(localStorage.getItem(DELAY_KEY) || "{}");
  } catch {
    return {};
  }
}
/** Remember the subtitle delay set for this video (0 forgets it). */
export function rememberSubDelay(videoPath: string, ms: number): void {
  const all = readDelays();
  delete all[videoPath];
  if (ms !== 0) all[videoPath] = ms;
  const keys = Object.keys(all);
  for (const k of keys.slice(0, Math.max(0, keys.length - 500))) delete all[k];
  try {
    localStorage.setItem(DELAY_KEY, JSON.stringify(all));
  } catch {}
}
/** The subtitle delay remembered for this video, in ms (0 if none). */
export function rememberedSubDelay(videoPath: string): number {
  const v = readDelays()[videoPath];
  return typeof v === "number" && Number.isFinite(v) ? v : 0;
}

// ── Remembered subtitle choice per video ───────────────────────────────

const CHOICE_KEY = "fvp.subtitleChoice.v1";
function readChoices(): Record<string, string> {
  try {
    return JSON.parse(localStorage.getItem(CHOICE_KEY) || "{}");
  } catch {
    return {};
  }
}
/** Remember the subtitle file the user picked for this video. */
export function rememberSubtitle(videoPath: string, subPath: string): void {
  const all = readChoices();
  delete all[videoPath];
  all[videoPath] = subPath;
  const keys = Object.keys(all);
  for (const k of keys.slice(0, Math.max(0, keys.length - 500))) delete all[k];
  try {
    localStorage.setItem(CHOICE_KEY, JSON.stringify(all));
  } catch {}
}

const sameFile = (a: string, b: string) => a.replace(/\//g, "\\").toLowerCase() === b.replace(/\//g, "\\").toLowerCase();

/**
 * Called once per file open (after libmpv has demuxed). Loads subtitles
 * automatically:
 *   1. The subtitle file the user picked for this video before (remembered).
 *   2. Otherwise, when no track is selected and mpv auto-loaded nothing,
 *      the best match in the video's folder or a Subs/Subtitles subfolder
 *      (e.g. "Subs\2 Eng.srt").
 * Then refreshes the track list + timeline entries.
 */
export async function autoLoadSubtitles(videoPath: string): Promise<void> {
  const { showToast } = useAppStore.getState();
  const still = () => useAppStore.getState().currentFile === videoPath;
  const delayMs = rememberedSubDelay(videoPath);
  if (delayMs !== 0 && still()) {
    useAppStore.setState({ subDelayMs: delayMs });
    void playback.setSubDelay(delayMs / 1000).catch(() => {});
  }
  try {
    const tracks = await subtitlesIpc.tracks();
    const remembered = readChoices()[videoPath];
    const already = (p: string) => tracks.some((t) => t.external && !!t.external_filename && sameFile(t.external_filename, p));

    let toLoad: string | null = null;
    let why: "remembered" | "found" = "found";
    if (remembered) {
      if (!already(remembered)) {
        toLoad = remembered;
        why = "remembered";
      }
    } else if (!tracks.some((t) => t.selected) && !tracks.some((t) => t.external)) {
      const cands = await subtitlesIpc.candidates(videoPath).catch(() => [] as string[]);
      if (cands.length > 0) toLoad = cands[0]!;
    }
    if (toLoad && still()) {
      try {
        await subtitlesIpc.add(toLoad);
        const sep = Math.max(videoPath.lastIndexOf("\\"), videoPath.lastIndexOf("/"));
        const folder = videoPath.slice(0, sep + 1);
        const shown = toLoad.startsWith(folder) ? toLoad.slice(folder.length) : toLoad;
        showToast(
          why === "remembered"
            ? `Subtitles: ${shown} (your earlier choice)`
            : `Subtitles loaded automatically: ${shown} — use the Subtitle menu to change`,
          "info",
          4500,
        );
      } catch (e) {
        if (why === "remembered") {
          showToast(`Couldn't load your saved subtitles (${toLoad}): ${e}`, "warn", 6000);
        }
      }
    }
  } catch {
    /* libmpv not ready / no file */
  }
  if (still()) await refreshSubtitleTracks();
}
