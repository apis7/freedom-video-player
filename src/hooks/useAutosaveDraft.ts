import { useEffect } from "react";
import { useAppStore, packLanes } from "../state/appStore";
import { profileIpc } from "../ipc";
import type { Marker, HistorySnapshot } from "../state/types";
import type { Snip, FreeFile, Fingerprint } from "../ipc/types";
import { flagsToDto } from "../ipc/types";
import { appendAuthorshipEvent } from "../utils/authorship";

const DEBOUNCE_MS = 500;

/** Shape returned by `loadDraftForFile` — flattened for the caller. */
export interface DraftFile {
  schema: 1;
  snips: Snip[];
  markers: Marker[];
  snipLanes: Record<string, number>;
  customCategories: string[];
  /** Present when the source was a FreeFile (new format). Lets the caller
   *  hydrate metadata / groups too. */
  freeFile?: FreeFile;
}

/** Empty/placeholder fingerprint used until the real one is computed. The
 *  scanner's loosened scoring (filename+size+duration → Exact) handles the
 *  case where libmpv-based fingerprinting failed for a file. */
function emptyFingerprint(): Fingerprint {
  return {
    filename: "",
    size_bytes: 0,
    container: "",
    codec: "",
    duration_ms: 0,
    phash_samples: [],
  };
}

// ── File-switch guard ────────────────────────────────────────────────
// Opening a file wipes the working state (snips: [] …) once libmpv has
// accepted it, then loads the new file's draft a moment later. Without a
// guard the debounce could fire in between and overwrite the new file's
// draft, before it had been read, with an empty profile. `openVideoPath`
// suspends autosave from before the open until the draft is loaded (or
// the open fails, in which case the old file's autosave resumes).
let suspended = 0;
let dirtyWhileSuspended = false;
/** True once this file is known to have an autosave on disk (loaded, or
 *  written by us). Until then a blank working state is never written, so
 *  merely playing a movie doesn't drop an empty sidecar next to it. */
let draftKnown = false;
let flushPending: (() => void) | null = null;
let saveNow: (() => void) | null = null;

/** Video whose autosave exists but couldn't be read/parsed. Never written
 *  while it's the current file, so an unread draft isn't overwritten. */
let blockedPath: string | null = null;
/** Per video: what we last saw of its autosave on disk — its mtime
 *  when we loaded or wrote it, and the snip ids it held. A different mtime
 *  at save time means someone else (the TV gateway on the Pi, another PC)
 *  wrote it since — see `writeDraft`. */
const disk = new Map<string, { mtime: number | null; ids: Set<string> }>();
/** Per video: what the loaded autosave carried that the working state
 *  doesn't hold — kept on rewrite instead of being reset (name, notes,
 *  created, and its fingerprint until a fresh one is computed). */
const loadedMeta = new Map<
  string,
  { name: string | null; notes: string | null; created: number | null; fingerprint: Fingerprint | null }
>();
/** Per video: content signature of the draft as just loaded and applied.
 *  A save whose content is identical is skipped — opening a video must
 *  not rewrite its autosave (that bumped its mtime and reset metadata). */
const appliedSig = new Map<string, string>();
/** draftKnown value to apply when the last hold is released. */
let pendingKnown = false;

/** `/dir/movie.mp4` → `/dir/movie.fvp-autosave.free` (mirrors the backend's
 *  `draft_path_for`; for messages only). */
export function draftPathFor(videoPath: string): string {
  const sep = Math.max(videoPath.lastIndexOf("\\"), videoPath.lastIndexOf("/"));
  const dir = videoPath.slice(0, sep + 1);
  const name = videoPath.slice(sep + 1);
  const dot = name.lastIndexOf(".");
  const stem = dot > 0 ? name.slice(0, dot) : name;
  return `${dir}${stem}.fvp-autosave.free`;
}

/** Call before resetting per-file state for a new file. Writes any
 *  pending edit for the current file first. Returns the previous
 *  "draft known" flag — pass it to `resumeAutosave` if the open fails and
 *  the old file stays loaded. */
export function suspendAutosave(): boolean {
  flushPending?.();
  suspended++;
  const prev = draftKnown;
  draftKnown = false;
  return prev;
}

/** The draft for `videoPath` was found on disk but couldn't be read.
 *  Autosave stays off for that file and the user is told where it is. */
export function blockAutosaveFor(videoPath: string, err: unknown): void {
  blockedPath = videoPath;
  const path = draftPathFor(videoPath);
  // eslint-disable-next-line no-console
  console.warn(`[fvp:autosave] draft unreadable, autosave paused: ${path}`, err);
  useAppStore
    .getState()
    .showToast(
      `Couldn't read this video's autosave:\n${path}\n(${String(err)})\n` +
        "Autosave is paused for this video so that file isn't overwritten. " +
        "Fix or move it, then reopen the video.",
      "error",
      15_000,
    );
}

/** Record the autosave as just loaded for `videoPath` (`mtime` taken
 *  BEFORE the read, null when there was none). `loaded` is the autosave's
 *  FreeFile when there was one and it has just been applied to the store. */
export function noteDraftOnDisk(
  videoPath: string,
  mtime: number | null,
  snipIds: string[],
  loaded: FreeFile | null = null,
): void {
  if (blockedPath === videoPath) blockedPath = null;
  disk.set(videoPath, { mtime, ids: new Set(snipIds) });
  if (loaded) {
    const m = loaded.payload?.metadata;
    const fp = loaded.payload?.fingerprint;
    loadedMeta.set(videoPath, {
      name: typeof m?.name === "string" ? m.name : null,
      notes: typeof m?.notes === "string" ? m.notes : null,
      created: typeof m?.created === "number" ? m.created : null,
      fingerprint: fp && typeof fp === "object" ? fp : null,
    });
    const st = useAppStore.getState();
    if (st.currentFile === videoPath) {
      appliedSig.set(videoPath, contentSig(buildFree(st, st.authorshipHistory, 0, videoPath)));
    }
  } else {
    loadedMeta.delete(videoPath);
    appliedSig.delete(videoPath);
  }
}

/** Call once the new file's draft has been loaded (or found absent). */
export function resumeAutosave(draftExists: boolean): void {
  pendingKnown = draftExists;
  releaseAutosaveHold();
}

/** Drop one hold without deciding "draft known" — for an open that was
 *  overtaken by a newer one (the newer open's `resumeAutosave` decides). */
export function releaseAutosaveHold(): void {
  suspended = Math.max(0, suspended - 1);
  if (suspended > 0) return;
  draftKnown = pendingKnown;
  if (dirtyWhileSuspended) {
    dirtyWhileSuspended = false;
    saveNow?.();
  }
}

/** Key-order-independent JSON (fingerprints parsed from disk and computed
 *  ones list their keys in different orders). */
function stableJson(v: unknown): string {
  if (Array.isArray(v)) return `[${v.map(stableJson).join(",")}]`;
  if (v && typeof v === "object") {
    const o = v as Record<string, unknown>;
    return `{${Object.keys(o)
      .sort()
      .filter((k) => o[k] !== undefined)
      .map((k) => `${JSON.stringify(k)}:${stableJson(o[k])}`)
      .join(",")}}`;
  }
  return JSON.stringify(v) ?? "null";
}

/** What an autosave "says", ignoring the bookkeeping that changes on every
 *  write (modified / created timestamps, authorship history). */
function contentSig(free: FreeFile): string {
  const { authorship_history: _h, metadata, ...rest } = free.payload;
  const { modified: _m, created: _c, ...meta } = metadata;
  return stableJson({ ...rest, metadata: meta });
}

/** The autosave FreeFile for the current working state. */
function buildFree(
  state: ReturnType<typeof useAppStore.getState>,
  history: ReturnType<typeof useAppStore.getState>["authorshipHistory"],
  nowSecs: number,
  videoPath: string,
): FreeFile {
  const kept = loadedMeta.get(videoPath);
  return {
    schema: 1,
    signature: null,
    pubkey: null,
    uploader: null,
    payload: {
      // Until this session's fingerprint is computed, keep the one the
      // loaded autosave had rather than writing an empty one over it.
      fingerprint: state.currentFileFingerprint ?? kept?.fingerprint ?? emptyFingerprint(),
      metadata: {
        name: kept?.name ?? "(autosaved)",
        movie_title: state.movieTitle,
        movie_year: state.movieYear,
        version: 1,
        notes: kept?.notes ?? null,
        created: kept?.created ?? nowSecs,
        modified: nowSecs,
        imdb_url: state.imdbUrl,
        aspect_ratio: state.aspectRatio.length > 0 ? state.aspectRatio : null,
        maps_filtered: state.mapsFiltered,
        maps_unfiltered: state.mapsUnfiltered,
        movie_director: state.movieDirector,
        movie_stars: state.movieStars,
        movie_plot: state.moviePlot,
        imdb_rating: state.imdbRating,
        imdb_id: state.imdbId,
        agenda_notice: state.agendaNotice,
        ...(state.profileAuthor ? { author: state.profileAuthor } : {}),
      },
      snips: state.snips,
      groups: state.groups,
      markers: state.markers,
      flags: flagsToDto(state.flags),
      work_stop_ms: state.workStopMs,
      completed_at: state.completedAt,
      authorship_history: history,
      ...(state.subtitleAllows.length > 0 ? { subtitle_allows: state.subtitleAllows } : {}),
    },
  };
}

function showSaveFailed(err: unknown): void {
  // eslint-disable-next-line no-console
  console.warn("autosave failed:", err);
  const s = useAppStore.getState();
  if (!s.autosaveErrorShown) {
    useAppStore.setState({ autosaveErrorShown: true });
    s.showToast(
      "Autosave failed — edits aren't being saved to disk. " +
        "Check that the video's folder is writable, or turn off Autosave to silence this.",
      "error",
      10_000,
    );
  }
}

/**
 * Write one autosave. If the file changed on disk since we last loaded or
 * wrote it (the TV gateway adds `tv-*` skip snips to it; another PC may
 * have saved it), re-read it first and keep any snips it has that we've
 * never seen — they're added to the working state too. Snips we saw and
 * the user since deleted are NOT brought back (`disk.ids`).
 */
async function writeDraft(videoPath: string, json: string): Promise<void> {
  if (blockedPath === videoPath) return;
  let toWrite = json;
  const seen = disk.get(videoPath);
  if (seen) {
    let now: number | null | undefined;
    try {
      now = await profileIpc.draftMtime(videoPath);
    } catch {
      now = undefined; // can't tell — the save below reports real failures
    }
    if (now != null && now !== seen.mtime) {
      let other: DraftFile | null;
      try {
        other = await loadDraftForFile(videoPath);
      } catch (err) {
        blockAutosaveFor(videoPath, err);
        return;
      }
      if (other) {
        const free = JSON.parse(json) as FreeFile;
        const have = new Set(free.payload.snips.map((s) => s.id));
        const extra = other.snips.filter((s) => !have.has(s.id) && !seen.ids.has(s.id));
        if (extra.length > 0) {
          free.payload.snips = [...free.payload.snips, ...extra];
          toWrite = JSON.stringify(free);
          // eslint-disable-next-line no-console
          console.log(
            `[fvp:autosave] merged ${extra.length} snip(s) written by another device`,
            extra.map((s) => s.id),
          );
          const st = useAppStore.getState();
          if (st.currentFile === videoPath) {
            const fresh = extra.filter((s) => !st.snips.some((x) => x.id === s.id));
            if (fresh.length > 0) {
              const snips = [...st.snips, ...fresh];
              useAppStore.setState({ snips, snipLanes: packLanes(snips, st.snipLanes) });
            }
            st.showToast(
              `Kept ${extra.length} snip${extra.length === 1 ? "" : "s"} added on another device (e.g. the TV).`,
              "info",
              6_000,
            );
          }
        }
      }
    }
  }
  try {
    const mtime = await profileIpc.saveDraft(videoPath, toWrite);
    const ids = (JSON.parse(toWrite) as FreeFile).payload.snips.map((s) => s.id);
    disk.set(videoPath, { mtime: mtime ?? null, ids: new Set(ids) });
  } catch (err) {
    showSaveFailed(err);
  }
}

function isBlank(s: ReturnType<typeof useAppStore.getState>): boolean {
  return (
    s.snips.length === 0 &&
    s.markers.length === 0 &&
    s.flags.length === 0 &&
    s.groups.length === 0 &&
    s.workStopMs == null &&
    s.completedAt == null &&
    s.imdbUrl == null &&
    s.aspectRatio.length === 0 &&
    s.movieTitle == null &&
    s.movieYear == null &&
    s.mapsFiltered == null &&
    s.mapsUnfiltered == null &&
    s.movieDirector == null &&
    s.movieStars.length === 0 &&
    s.moviePlot == null &&
    s.imdbRating == null &&
    s.imdbId == null &&
    s.agendaNotice == null &&
    s.subtitleAllows.length === 0
  );
}

/**
 * Watches Creator's working state and autosaves to a sidecar
 * `.fvp-autosave.free` next to the video on every change (debounced ~500ms).
 *
 * The autosave payload is a full `FreeFile` (same schema as a manually-
 * exported profile) so the profile scanner picks it up alongside any user-
 * exported `.free` files. The autosave file's name (`*.fvp-autosave.free`)
 * keeps it distinguishable from manual exports.
 *
 * Only writes when `autosaveDraft` is on and a file is loaded.
 */
export function useAutosaveDraft() {
  useEffect(() => {
    let timer: ReturnType<typeof setTimeout> | null = null;
    let lastSerialized = "";
    // Writes run one at a time, in order.
    let chain: Promise<void> = Promise.resolve();

    const flush = (videoPath: string, json: string) => {
      if (json === lastSerialized) return;
      lastSerialized = json;
      draftKnown = true;
      chain = chain.then(() => writeDraft(videoPath, json)).catch((err) => {
        // eslint-disable-next-line no-console
        console.warn("autosave write chain:", err);
      });
    };

    const unsub = useAppStore.subscribe((state, prev) => {
      const changed =
        state.snips !== prev.snips ||
        state.markers !== prev.markers ||
        state.flags !== prev.flags ||
        state.workStopMs !== prev.workStopMs ||
        state.completedAt !== prev.completedAt ||
        state.snipLanes !== prev.snipLanes ||
        state.customCategories !== prev.customCategories ||
        state.groups !== prev.groups ||
        state.imdbUrl !== prev.imdbUrl ||
        state.aspectRatio !== prev.aspectRatio ||
        state.movieTitle !== prev.movieTitle ||
        state.movieYear !== prev.movieYear ||
        state.mapsFiltered !== prev.mapsFiltered ||
        state.mapsUnfiltered !== prev.mapsUnfiltered ||
        state.movieDirector !== prev.movieDirector ||
        state.movieStars !== prev.movieStars ||
        state.moviePlot !== prev.moviePlot ||
        state.imdbRating !== prev.imdbRating ||
        state.imdbId !== prev.imdbId ||
        state.agendaNotice !== prev.agendaNotice ||
        state.subtitleAllows !== prev.subtitleAllows ||
        state.currentFile !== prev.currentFile ||
        state.currentFileFingerprint !== prev.currentFileFingerprint ||
        state.autosaveDraft !== prev.autosaveDraft;
      if (!changed) return;
      if (suspended > 0) {
        dirtyWhileSuspended = true;
        return;
      }
      schedule(state);
    });

    const schedule = (state: ReturnType<typeof useAppStore.getState>) => {
      if (!state.autosaveDraft || !state.currentFile) return;
      if (state.currentFile === blockedPath) return;
      if (!draftKnown && isBlank(state)) return;

      const videoPath = state.currentFile;
      const nowSecs = Math.floor(Date.now() / 1000);
      // Same content as the autosave just loaded for this video → nothing
      // to write (no authorship event either: nothing was edited).
      const loadedSig = appliedSig.get(videoPath);
      if (loadedSig !== undefined) {
        if (contentSig(buildFree(state, state.authorshipHistory, nowSecs, videoPath)) === loadedSig) {
          if (timer) clearTimeout(timer);
          timer = null;
          flushPending = null;
          return;
        }
        appliedSig.delete(videoPath);
      }
      // Append an authorship event (dedup'd by handle+day so we don't
      // accumulate hundreds of identical entries during one editing
      // session). Updates the store so the next render reflects it.
      const history = appendAuthorshipEvent(
        state.authorshipHistory,
        state.authorHandle,
        nowSecs,
      );
      if (history !== state.authorshipHistory) {
        useAppStore.setState({ authorshipHistory: history });
      }
      const free = buildFree(state, history, nowSecs, videoPath);
      const json = JSON.stringify(free);
      if (timer) clearTimeout(timer);
      const run = () => {
        if (timer) clearTimeout(timer);
        timer = null;
        flushPending = null;
        flush(videoPath, json);
      };
      flushPending = run;
      timer = setTimeout(run, DEBOUNCE_MS);
    };
    saveNow = () => schedule(useAppStore.getState());

    // Closing / reloading the window: write the pending edit now instead
    // of losing the last ≤500 ms of work (the write is queued over IPC
    // before the page goes).
    const onBeforeUnload = () => flushPending?.();
    window.addEventListener("beforeunload", onBeforeUnload);

    return () => {
      window.removeEventListener("beforeunload", onBeforeUnload);
      // Flush, don't drop, an edit still waiting for its debounce.
      flushPending?.();
      if (timer) clearTimeout(timer);
      flushPending = null;
      saveNow = null;
      unsub();
    };
  }, []);
}

/**
 * Load the saved draft/autosave for a video. Returns null when there is
 * none; THROWS when one exists but couldn't be read or parsed (so callers
 * can keep it from being overwritten — see `blockAutosaveFor`). Handles
 * BOTH formats:
 *   - New: `.fvp-autosave.free` → JSON FreeFile (also written by the TV
 *     gateway on the Pi)
 *   - Legacy: `.fvp-draft.json` → JSON DraftFile (pre-rename)
 *
 * The Tauri backend's `load_draft` already falls back to the legacy path
 * when the new one is missing, so we just need to detect the shape here.
 */
export async function loadDraftForFile(videoPath: string): Promise<DraftFile | null> {
  const json = await profileIpc.loadDraft(videoPath);
  if (!json) return null;
  const parsed = JSON.parse(json) as unknown;
  if (typeof parsed !== "object" || parsed === null) {
    throw new Error("autosave is not a JSON object");
  }

  // FreeFile shape: { schema, payload: { snips, markers, groups, ... } }
  if (
    "payload" in parsed &&
    typeof (parsed as { payload?: unknown }).payload === "object" &&
    (parsed as { payload?: unknown }).payload !== null
  ) {
    const ff = parsed as FreeFile;
    const snips = ff.payload.snips ?? [];
    if (!Array.isArray(snips)) throw new Error("autosave snips is not a list");
    return {
      schema: 1,
      snips,
      markers: ff.payload.markers ?? [],
      snipLanes: {},
      customCategories: [],
      freeFile: ff,
    };
  }

  // Legacy DraftFile shape: { schema: 1, snips, markers, snipLanes, customCategories }
  const draft = parsed as DraftFile;
  if (draft.schema !== 1 || !Array.isArray(draft.snips)) {
    throw new Error("autosave has an unknown format");
  }
  return {
    schema: 1,
    snips: draft.snips,
    markers: draft.markers ?? [],
    snipLanes: draft.snipLanes ?? {},
    customCategories: draft.customCategories ?? [],
  };
}

export type { HistorySnapshot };
