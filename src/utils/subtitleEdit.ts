import { useAppStore } from "../state/appStore";
import { playback, subtitlesIpc } from "../ipc";
import type { SubtitleEntry } from "../ipc";
import {
  refreshSubtitleTracks,
  rememberSubDelay,
  rememberSubtitle,
  setSubtitleEntriesSource,
  subtitleEntriesSource,
} from "./addSubtitleFlow";

/**
 * Subtitle editing (Creator → Subs row). Edits are never written over the
 * user's original file: they go to "<name>-fvp.srt" beside it (or beside
 * the video, for embedded subtitles). Editing an -fvp file again
 * overwrites it in place.
 */

const splitPath = (p: string) => {
  const sep = Math.max(p.lastIndexOf("\\"), p.lastIndexOf("/"));
  const dir = p.slice(0, sep + 1);
  const name = p.slice(sep + 1);
  const dot = name.lastIndexOf(".");
  return { dir, stem: dot > 0 ? name.slice(0, dot) : name, ext: dot > 0 ? name.slice(dot + 1) : "" };
};

/** The external file the loaded entries came from, or null (embedded / none). */
export function editableSourceFile(): string | null {
  const src = subtitleEntriesSource();
  return src && !src.startsWith("embedded:") ? src : null;
}

/** Where the editor saves: the source itself when it's already an -fvp.srt. */
export function fvpSubtitlePath(videoPath: string): string {
  const src = editableSourceFile();
  if (src) {
    const { dir, stem, ext } = splitPath(src);
    if (/-fvp$/i.test(stem) && ext.toLowerCase() === "srt") return src;
    return `${dir}${stem}-fvp.srt`;
  }
  const { dir, stem } = splitPath(videoPath);
  return `${dir}${stem}-fvp.srt`;
}

/** "h:mm:ss.mmm" — the editor's time format. */
export function formatSubTime(ms: number): string {
  const t = Math.max(0, Math.round(ms));
  const h = Math.floor(t / 3_600_000);
  const m = Math.floor(t / 60_000) % 60;
  const s = Math.floor(t / 1000) % 60;
  return `${h}:${String(m).padStart(2, "0")}:${String(s).padStart(2, "0")}.${String(t % 1000).padStart(3, "0")}`;
}

/** Parse "h:mm:ss.mmm", "mm:ss.mmm" or "ss.mmm" (comma or dot) → ms; null if invalid. */
export function parseSubTime(text: string): number | null {
  const m = text.trim().match(/^(?:(?:(\d+):)?(\d{1,2}):)?(\d{1,2})(?:[.,](\d{1,3}))?$/);
  if (!m) return null;
  const [, h, mi, s, frac] = m;
  if (Number(s) > 59 || (mi !== undefined && Number(mi) > 59 && h !== undefined)) return null;
  return (
    Number(h ?? 0) * 3_600_000 +
    Number(mi ?? 0) * 60_000 +
    Number(s) * 1000 +
    (frac ? Number(frac.padEnd(3, "0")) : 0)
  );
}

/**
 * Save edited entries to the -fvp.srt, load it as the selected track, and
 * optionally bake the current subtitle delay into the times and/or move
 * the original file to the Recycle Bin. Returns the saved path.
 */
export async function saveEditedSubtitles(
  entries: SubtitleEntry[],
  opts: { bakeDelay: boolean; trashOriginal: boolean },
): Promise<string> {
  const state = useAppStore.getState();
  const video = state.currentFile;
  if (!video) throw new Error("No video open.");
  const source = editableSourceFile();
  const target = fvpSubtitlePath(video);
  const delay = opts.bakeDelay ? state.subDelayMs : 0;

  const out = entries
    .map((e) => ({
      start_ms: Math.max(0, e.start_ms + delay),
      end_ms: Math.max(0, e.end_ms + delay),
      text: e.text,
    }))
    .filter((e) => e.text.trim().length > 0)
    .sort((a, b) => a.start_ms - b.start_ms);

  await subtitlesIpc.writeFile(target, out);
  const replaces = source && source !== target ? source : null;
  await subtitlesIpc.replace(target, replaces);
  rememberSubtitle(video, target);
  // Store the text as the parser would read it back (lines joined by a
  // space), so the timeline matches what AutoSnip etc. see after a reload.
  useAppStore.setState({
    subtitleEntries: out.map((e) => ({ ...e, text: e.text.split(/\r?\n/).filter((l) => l.trim()).join(" ") })),
  });
  setSubtitleEntriesSource(video, target);

  if (delay !== 0) {
    useAppStore.setState({ subDelayMs: 0 });
    void playback.setSubDelay(0).catch(() => {});
    rememberSubDelay(video, 0);
  }
  if (opts.trashOriginal && replaces) {
    try {
      await subtitlesIpc.trashFile(replaces);
    } catch (err) {
      useAppStore.getState().showToast(`Saved, but the original wasn't removed:\n${err}`, "warn", 8000);
    }
  }
  await refreshSubtitleTracks();
  return target;
}

/** Saves run one at a time, so quick successive drags land in order. */
let saveQueue: Promise<unknown> = Promise.resolve();

/**
 * Shift one subtitle line by `deltaMs` (Creator Subs row, Ctrl+drag) and
 * save straight to the -fvp.srt. The timeline updates at once; if the save
 * fails the line snaps back.
 */
export function moveSubtitleLine(index: number, deltaMs: number): void {
  const before = useAppStore.getState().subtitleEntries;
  const line = before[index];
  if (!line || deltaMs === 0) return;
  const shift = Math.max(deltaMs, -line.start_ms);
  const moved = before.map((e, i) =>
    i === index ? { ...e, start_ms: e.start_ms + shift, end_ms: e.end_ms + shift } : e,
  );
  useAppStore.setState({ subtitleEntries: moved });
  saveQueue = saveQueue.then(async () => {
    try {
      const path = await saveEditedSubtitles(useAppStore.getState().subtitleEntries, {
        bakeDelay: false,
        trashOriginal: false,
      });
      const name = path.split(/[\/]/).pop() ?? path;
      useAppStore.getState().showToast(`Subtitle line moved ${shift > 0 ? "+" : ""}${(shift / 1000).toFixed(2)}s · saved to ${name}`, "info", 2500);
    } catch (err) {
      useAppStore.setState({ subtitleEntries: before });
      useAppStore.getState().showToast(`Couldn't save the moved subtitle line:\n${err}`, "error", 8000);
    }
  });
}
