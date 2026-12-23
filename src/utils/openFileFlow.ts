import { open } from "@tauri-apps/plugin-dialog";
import { withAutoActive } from "./profileMatches";
import { useAppStore, packLanes } from "../state/appStore";
import { DEFAULT_CATEGORIES } from "../state/categories";
import { playback, profileIpc } from "../ipc";
import { libraryIpc } from "../ipc/library";
import { flagsFromDto } from "../ipc/types";
import {
  blockAutosaveFor,
  loadDraftForFile,
  noteDraftOnDisk,
  releaseAutosaveHold,
  resumeAutosave,
  suspendAutosave,
} from "../hooks/useAutosaveDraft";
import { beginFileChange, cancelFileChange, commitFileChange } from "../hooks/useMpvEventBridge";
import { hasUnsavedWork, confirmDiscardUnsaved } from "./unsavedWork";
import { autoLoadSubtitles } from "./addSubtitleFlow";
import { pushRecentFile } from "./recentFiles";
import { loadBookmarks } from "./bookmarks";
import { buildQueueForFile } from "./queue";
import type { DetectedProfile } from "../state/types";

/** Best-effort: ensure the file's parent directory is a watched
 *  library folder, so the indexer picks it up. Idempotent — does
 *  nothing if the path is already inside an existing watched folder
 *  (recursive or not). Silent on failure; the library is a
 *  convenience feature, not the playback path. */
async function ensureFileIndexed(filePath: string): Promise<void> {
  try {
    const folders = await libraryIpc.listFolders();
    const normPath = filePath.replace(/\\/g, "/").toLowerCase();
    for (const f of folders) {
      const root = f.path.replace(/\\/g, "/").toLowerCase();
      const rootSep = root.endsWith("/") ? root : `${root}/`;
      if (normPath.startsWith(rootSep)) {
        if (f.recursive) return; // already covered
        // Non-recursive: only covers direct children. Compare parent.
        const parentEnd = normPath.lastIndexOf("/");
        const parent = parentEnd > 0 ? normPath.slice(0, parentEnd) : normPath;
        if (parent === root) return;
      }
    }
    // Not covered → add the file's parent as a non-recursive folder
    // so we don't accidentally suck in a whole drive of unrelated
    // movies. The user explicitly opted in by opening this file.
    const lastSep = Math.max(
      filePath.lastIndexOf("\\"),
      filePath.lastIndexOf("/"),
    );
    if (lastSep <= 0) return;
    const parentDir = filePath.slice(0, lastSep);
    await libraryIpc.addFolder(parentDir, false);
    console.log(`[fvp:open] auto-added library folder: ${parentDir}`);
  } catch (err) {
    // Non-fatal; user might have library disabled or the path is
    // unreadable. Just log.
    console.log(`[fvp:open] ensureFileIndexed skipped: ${err}`);
  }
}

const VIDEO_EXTENSIONS = [
  "mkv", "mp4", "avi", "mov", "m4v", "webm", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts",
];
const AUDIO_EXTENSIONS = ["mp3", "flac", "wav", "ogg", "opus", "m4a", "aac"];
const LOADING_FALLBACK_MS = 4000;
const LOADING_TIMEOUT_MS = 10_000;

// Open generations. Each openVideoPath takes a new, increasing one and
// passes it to the backend (which skips a load that a newer open has
// overtaken); only the newest open's completion touches the store.
// Time-based so it keeps increasing across a webview reload (the backend
// remembers the highest it has seen).
let lastOpenGen = 0;
function nextOpenGen(): number {
  lastOpenGen = Math.max(Date.now() * 1000, lastOpenGen + 1);
  return lastOpenGen;
}

// Module-level gate so rapid double-clicks of "Open file" don't fire two
// dialogs / two concurrent libmpv opens.
let openInProgress = false;

export async function openFileFlow(): Promise<void> {
  if (openInProgress) return;
  openInProgress = true;
  try {
    if (hasUnsavedWork()) {
      if (!(await confirmDiscardUnsaved("Opening another file"))) return;
    }

    const selected = await open({
      multiple: false,
      filters: [
        { name: "Video", extensions: VIDEO_EXTENSIONS },
        { name: "Audio", extensions: AUDIO_EXTENSIONS },
        { name: "FVP Profile", extensions: ["free"] },
        { name: "All files", extensions: ["*"] },
      ],
    });
    if (typeof selected !== "string" || selected.length === 0) return;

    // .free files route through the resolve-then-load helper instead of
    // straight-to-libmpv — a profile by itself is meaningless without a
    // video to apply it to.
    if (selected.toLowerCase().endsWith(".free")) {
      await openFreeFile(selected);
      return;
    }

    await openVideoPath(selected);
  } finally {
    openInProgress = false;
  }
}

/**
 * Load a `.free` profile, then open the video it was authored against.
 *
 * Resolution order for the video:
 *   1. Same folder as the .free, filename from `payload.fingerprint.filename`
 *   2. Failing that, prompt the user with a file picker — they must
 *      select a video for the profile to apply to. A profile is
 *      worthless on its own; we never silently no-op.
 *
 * The video, once opened, fires the normal profile-scan path which will
 * detect the .free and auto-activate it (if the fingerprint matches).
 *
 * Used by both the cli-open-file event (file association) and the
 * "Open file…" dialog when the user picks a .free directly.
 */
export async function openFreeFile(freePath: string): Promise<void> {
  console.log(`[fvp:open] openFreeFile: ${freePath}`);

  // Step 1: load the profile.
  let profile;
  try {
    profile = await profileIpc.loadProfile(freePath);
  } catch (err) {
    alert(
      `Could not read the profile file:\n\n${freePath}\n\nError: ${err}\n\n` +
        `The file may be corrupted or saved by an incompatible version of FVP.`,
    );
    return;
  }

  // Step 2: try to find the associated video next to the .free.
  const freeDir = freePath.replace(/[\\/][^\\/]+$/, "");
  const declaredFilename = profile.payload.fingerprint.filename;
  const sep = freePath.includes("\\") ? "\\" : "/";
  let videoPath: string | null = null;

  if (declaredFilename && declaredFilename.length > 0) {
    const candidate = `${freeDir}${sep}${declaredFilename}`;
    try {
      const exists = await profileIpc.fileExists(candidate);
      if (exists) {
        console.log(`[fvp:open] resolved video next to .free: ${candidate}`);
        videoPath = candidate;
      } else {
        console.log(
          `[fvp:open] declared filename "${declaredFilename}" not found in ${freeDir} — will prompt user`,
        );
      }
    } catch {
      // file_exists shouldn't throw — fall through to prompt.
    }
  }

  // Step 3: prompt for video if not auto-resolved.
  if (!videoPath) {
    const profileName = profile.payload.metadata.name || "(unnamed)";
    const declared = declaredFilename || "(unknown filename)";
    alert(
      `Profile "${profileName}" loaded — but its video isn't where the profile expected.\n\n` +
        `Expected next to the profile:\n  ${declared}\n\n` +
        `Pick the video file the profile should apply to.`,
    );
    const picked = await open({
      multiple: false,
      filters: [
        { name: "Video", extensions: VIDEO_EXTENSIONS },
        { name: "Audio", extensions: AUDIO_EXTENSIONS },
        { name: "All files", extensions: ["*"] },
      ],
    });
    if (typeof picked !== "string" || picked.length === 0) {
      // User cancelled — leave the app in whatever state it was in.
      console.log("[fvp:open] user cancelled video picker for .free");
      return;
    }
    if (picked.toLowerCase().endsWith(".free")) {
      alert("That's another profile file. Please pick a video.");
      return;
    }
    videoPath = picked;
  }

  // Step 4: open the video. The normal scan-folder flow inside
  // openVideoPath will find the .free and auto-detect it. If the user
  // picked a video from a DIFFERENT folder than the .free, the scanner
  // won't find this .free — but the user can re-export from Creator
  // mode if they want a sidecar at the new location.
  await openVideoPath(videoPath);
}

/**
 * Shared open-file routine used by both the Open File dialog and drag-drop.
 * Clears per-file state, kicks libmpv, schedules the load-timeout prompt,
 * then restores draft + scans for .free profiles.
 */
export interface OpenVideoOptions {
  /** Which top-level mode to land in after the video loads. Defaults to
   *  "player". The Library "Edit profile…" path passes "creator" so the
   *  video opens in the Profile Creator timeline instead of full-bleed
   *  playback. */
  targetMode?: "player" | "creator";
  /** Whether to start playback immediately after the file loads. Defaults
   *  to true. The Edit Profile path passes false because the Creator
   *  workflow is "pause + mark snips," not "play through." */
  autoPlay?: boolean;
  /** When true, don't rebuild the Player queue from the folder — used by
   *  Next/Previous/auto-advance which already manage the queue index. */
  keepQueue?: boolean;
}

export async function openVideoPath(
  selected: string,
  options: OpenVideoOptions = {},
): Promise<void> {
  const targetMode = options.targetMode ?? "player";
  const autoPlay = options.autoPlay ?? true;
  console.log(
    `[fvp:open] openVideoPath: ${selected} targetMode=${targetMode} autoPlay=${autoPlay}`,
  );
  // Hold autosave from here until the new file's draft is loaded — see
  // useAutosaveDraft. On a failed open the old file stays loaded and its
  // autosave resumes as it was.
  const prevDraftKnown = suspendAutosave();
  const gen = nextOpenGen();
  const isLatest = () => gen === lastOpenGen;
  const prevState = useAppStore.getState();
  const prevFile = prevState.currentFile;
  const prevPosition = prevState.position;
  const prevDuration = prevState.duration;
  // The old file's position / duration must not leak into the new file:
  // the Apply Engine waits for the new file's first real time-pos.
  beginFileChange();
  // Only the loading flags + playhead change before the open succeeds; the
  // old file's snips / markers / history stay intact until then.
  useAppStore.setState({
    loading: true,
    videoReady: false,
    loadingTimedOut: false,
    position: 0,
    duration: 0,
  });

  // Load timeout: if `loading` is still true after LOADING_TIMEOUT_MS, ask
  // the user whether to keep waiting or cancel. Fires once per open.
  const timeoutTimer = setTimeout(() => {
    const s = useAppStore.getState();
    if (s.loading && s.currentFile === selected) {
      useAppStore.setState({ loadingTimedOut: true });
    }
  }, LOADING_TIMEOUT_MS);

  try {
    try {
      await playback.openFile(selected, gen);
    } catch (err) {
      if (!isLatest()) {
        // Overtaken by a newer open: its outcome is the one that counts.
        releaseAutosaveHold();
        return;
      }
      throw err;
    }
    if (!isLatest()) {
      // A newer open started while this one was loading; it owns the store.
      releaseAutosaveHold();
      return;
    }
    resetPerFileState(prevFile !== selected);
    useAppStore.setState({ currentFile: selected, playing: autoPlay });
    commitFileChange();
    // Switch to the requested mode. Covers BOTH:
    //   - "player" (default) for cli-open-file, drag-drop, recent-files,
    //     BrokenFileModal recovery, etc.
    //   - "creator" for the Library "Edit profile…" path so the user
    //     lands directly in the Profile Creator timeline.
    useAppStore.setState({ mode: targetMode });
    // If the caller asked us NOT to auto-play (Creator flow), explicitly
    // pause libmpv. Without this, the play command issued by
    // playback.openFile's internal start sequence would actually start
    // playback even though our Zustand `playing` is false.
    if (!autoPlay) {
      void playback.pause().catch(() => {});
    }
    pushRecentFile(selected);
    // 3D: clear any filter from the previous file, then detect + apply
    // (async — never blocks playback start).
    void import("./stereo").then(({ applyStereoForFile }) => applyStereoForFile(selected));
    // Restore per-file bookmarks + re-apply session-level adjustments
    // (night mode, subtitle scale/pos) that persist across files.
    {
      const st = useAppStore.getState();
      useAppStore.setState({ bookmarks: loadBookmarks(selected) });
      if (st.nightMode) void playback.setNightMode(true).catch(() => {});
      if (st.subScale !== 1) void playback.setSubScale(st.subScale).catch(() => {});
      if (st.subPos !== 100) void playback.setSubPos(st.subPos).catch(() => {});
    }
    // Snapshot chapters once libmpv has demuxed the container.
    setTimeout(() => {
      if (useAppStore.getState().currentFile !== selected) return;
      void playback
        .chapters()
        .then((ch) => {
          if (useAppStore.getState().currentFile === selected) {
            useAppStore.setState({ chapters: ch });
          }
        })
        .catch(() => {});
    }, 1500);
    // Build the Player-mode queue from sibling media in the same folder,
    // but only for a normal play-through (not Creator / Edit-profile) and
    // not when Next/Previous is driving the load.
    if (targetMode === "player" && autoPlay && !options.keepQueue) {
      void buildQueueForFile(selected).catch(() => {});
    }
    // Auto-add the played file's parent directory to the library
    // index. Runs regardless of `libraryEnabled` — the user might be
    // in Player-only mode but still wants the library to learn the
    // file exists. Skips when the path is already inside an existing
    // watched folder.
    void ensureFileIndexed(selected);
    setTimeout(() => {
      // Belt-and-suspenders — clear loading if no event fired by now.
      if (useAppStore.getState().currentFile === selected) {
        useAppStore.setState({ loading: false });
      }
    }, LOADING_FALLBACK_MS);

    // Subtitle tracks aren't available immediately — give libmpv a beat to
    // demux, then snapshot what's there.
    setTimeout(() => {
      if (useAppStore.getState().currentFile === selected) {
        // Remembered / discovered subtitles (incl. Subs\ subfolders), then
        // refresh the track list + timeline entries.
        void autoLoadSubtitles(selected);
      }
    }, 1500);

    // Restore saved draft (precedence over auto-loading a detected .free).
    // The mtime is read BEFORE the draft so a write by another device in
    // between is caught (and merged) at the next autosave. An autosave that
    // exists but can't be read keeps autosave off for this file.
    void (async () => {
      let found = false;
      try {
        const mtime = await profileIpc.draftMtime(selected).catch(() => null);
        const draft = await loadDraftForFile(selected);
        found = draft != null;
        if (useAppStore.getState().currentFile === selected) {
          if (draft) applyDraft(draft, selected);
          // With the applied FreeFile, so opening doesn't rewrite the
          // autosave (or reset its name / notes / created).
          noteDraftOnDisk(
            selected,
            mtime,
            draft ? draft.snips.map((sn) => sn.id) : [],
            draft?.freeFile ?? null,
          );
        }
      } catch (err) {
        blockAutosaveFor(selected, err);
      } finally {
        resumeAutosave(found);
      }
    })();

    // Quick profile pass, no delay (benchmark finding 6): a `.free` right
    // beside the video that is certainly its own (autosave pairing, or the
    // recorded filename + byte size) takes effect immediately, so a snip in
    // the first seconds fires. Only a directory listing + the small .free
    // files are read — nothing that competes with libmpv's initial demux.
    // The full fingerprint scan below still runs later and replaces this.
    let quickActive: Map<string, boolean> | null = null;
    void (async () => {
      try {
        const quick = await profileIpc.quickScanSidecarProfiles(selected);
        const st = useAppStore.getState();
        if (quick.length === 0 || st.currentFile !== selected || !st.profileScanPending) return;
        if (st.detectedProfiles.length > 0) return;
        const detected = withAutoActive(quick);
        quickActive = new Map(detected.map((d) => [d.path, d.active]));
        console.log(
          `[fvp:open] quick profile pass: ${detected.filter((d) => d.active).length} active before the full scan`,
          detected.map((d) => d.path),
        );
        useAppStore.setState({ detectedProfiles: detected });
      } catch (err) {
        console.warn("[fvp:open] quick profile pass failed (full scan follows):", err);
      }
    })();

    // Compute fingerprint in background and cache on the store so the
    // autosave can embed it in the `.fvp-autosave.free` sidecar.
    // 800ms delay so libmpv gets first dibs on SMB-share bandwidth —
    // running fingerprint + profile scan in parallel with the initial
    // demux can starve the video stream of bytes on slow shares,
    // resulting in audio-only / black-screen playback.
    void (async () => {
      try {
        await new Promise((r) => setTimeout(r, 800));
        if (useAppStore.getState().currentFile !== selected) return;
        const fp = await profileIpc.computeFingerprint(selected);
        if (useAppStore.getState().currentFile === selected) {
          useAppStore.setState({ currentFileFingerprint: fp });
          console.log(
            `[fvp:open] fingerprint cached (duration_ms=${fp.duration_ms}, size=${fp.size_bytes}, phash_samples=${fp.phash_samples.length})`,
          );
        }
      } catch (err) {
        console.warn("[fvp:open] computeFingerprint failed:", err);
      }
    })();

    // Same logic as fingerprint — defer the profile-folder scan so the
    // initial libmpv demux gets first dibs on SMB bandwidth.
    void (async () => {
      try {
        await new Promise((r) => setTimeout(r, 1200));
        if (useAppStore.getState().currentFile !== selected) return;
        const matches = await profileIpc.scanFolderForProfiles(selected);
        let detected = await withPendingActivation(selected, withAutoActive(matches));
        // Keep any on/off switch the user flipped on a quick-pass profile
        // while the full scan was running.
        if (quickActive) {
          const current = useAppStore.getState().detectedProfiles;
          const toggled = new Map(
            current
              .filter((d) => quickActive!.has(d.path) && quickActive!.get(d.path) !== d.active)
              .map((d) => [d.path, d.active]),
          );
          if (toggled.size > 0) {
            detected = detected.map((d) => (toggled.has(d.path) ? { ...d, active: toggled.get(d.path)! } : d));
          }
        }
        const activeCount = detected.filter((d) => d.active).length;
        console.log(
          `[fvp:open] profile scan returned ${matches.length} match(es), ` +
            `${activeCount} auto-active (exact). Detected:`,
          detected.map((d) => ({
            path: d.path,
            quality: d.score.quality,
            snips: d.profile.payload.snips.length,
            active: d.active,
          })),
        );
        if (useAppStore.getState().currentFile === selected) {
          useAppStore.setState({ detectedProfiles: detected, profileScanPending: false });
          // Now that scan finished, evaluate whether to surface the
          // safety banner. Triggered AFTER scan so detectedProfiles
          // reflects reality (and corrects any banner shown earlier).
          const { evaluateSafetyBanner } = await import("./safetyBanner");
          evaluateSafetyBanner({ afterScan: true });
        }
      } catch (err) {
        console.error("[fvp:open] scan_folder_for_profiles FAILED:", err);
        if (useAppStore.getState().currentFile === selected) {
          useAppStore.setState({ profileScanPending: false });
        }
      }
    })();
  } catch (err) {
    // The old file (if any) is still loaded with its state intact.
    resumeAutosave(prevDraftKnown);
    cancelFileChange();
    useAppStore.setState({
      loading: false,
      loadingTimedOut: false,
      videoReady: true,
      position: prevPosition,
      duration: prevDuration,
    });
    console.error("openFile failed:", err);
    alert(`Failed to open file:\n${err}`);
  } finally {
    clearTimeout(timeoutTimer);
  }
}

/** Replace the old file's per-file state. Runs only once the new file
 *  has opened, so a failed open leaves the old file's work untouched. */
function resetPerFileState(differentFile: boolean): void {
  useAppStore.setState({
    currentFileFingerprint: null,
    autosaveErrorShown: false,
    detectedProfiles: [],
    profileScanPending: true,
    snips: [],
    selectedSnipId: null,
    selectedSnipIds: [],
    activeSnipEdge: null,
    snipLanes: {},
    markers: [],
    flags: [],
    workStopMs: null,
    completedAt: null,
    past: [],
    future: [],
    skipThatPendingStartMs: null,
    skipThatTrayActiveAt: null,
    freezeFrameSrc: null,
    subtitleTracks: [],
    subtitleEntries: [],
    audioTracks: [],
    videoTracks: [],
    deinterlaceOn: false,
    // Player adjustments reset per file (night mode persists across files).
    subDelayMs: 0,
    audioDelayMs: 0,
    videoRotate: 0,
    colorEq: { brightness: 0, contrast: 0, gamma: 0, saturation: 0 },
    chapters: [],
    bookmarks: [],
    imdbUrl: null,
    groups: [],
    authorshipHistory: [],
    aspectRatio: "",
    movieTitle: null,
    movieYear: null,
    mapsFiltered: null,
    mapsUnfiltered: null,
    movieDirector: null,
    movieStars: [],
    moviePlot: null,
    imdbRating: null,
    imdbId: null,
    agendaNotice: null,
    profileAuthor: null,
    subtitleAllows: [],
    cleanSubsMasked: 0,
    cleanSubsFlags: [],
    agendaPlaying: false,
    // Reset save tracking for the new file. Tracker will recompute on the
    // first state change after this clear; empty + no saved-snapshot = clean.
    lastSavedSnapshot: null,
    unsavedSinceExport: false,
    lastSavedPath: null,
    ...(differentFile ? { snipFilterCategory: null } : {}),
  });
  // Clear any aspect override from a previous file before the new file
  // gets a chance to set its own (or fall back to native).
  void playback.setAspectRatio("").catch(() => {});
  // Reset per-file playback adjustments in libmpv. Night mode + subtitle
  // scale/pos are session preferences and get re-applied after the new
  // file loads (below).
  void playback.setSubDelay(0).catch(() => {});
  void playback.setAudioDelay(0).catch(() => {});
  void playback.setVideoRotate(0).catch(() => {});
  (["brightness", "contrast", "gamma", "saturation"] as const).forEach((k) =>
    void playback.setVideoEq(k, 0).catch(() => {}),
  );
}

function mergeCustomCategories(
  draft: import("../hooks/useAutosaveDraft").DraftFile,
): string[] {
  const out = [...useAppStore.getState().customCategories];
  const used = [...draft.customCategories, ...draft.snips.flatMap((s) => s.categories)];
  for (const c of used) {
    if (!DEFAULT_CATEGORIES.includes(c) && !out.includes(c)) out.push(c);
  }
  return out;
}

/** Apply a loaded draft to the store, warning if any snip extends past
 *  the current video's duration (likely a fingerprint mismatch). */
function applyDraft(
  draft: import("../hooks/useAutosaveDraft").DraftFile,
  selected: string,
): void {
  // Pull groups + imdbUrl + authorship history from the wrapped FreeFile
  // when present (new `.fvp-autosave.free` format). Legacy
  // `.fvp-draft.json` files don't carry those, so we leave them at
  // defaults in that case.
  const groups = draft.freeFile?.payload.groups ?? [];
  const meta = draft.freeFile?.payload.metadata;
  const imdbUrl = meta?.imdb_url ?? null;
  const authorshipHistory = draft.freeFile?.payload.authorship_history ?? [];
  const aspectRatio = meta?.aspect_ratio ?? "";
  useAppStore.setState({
    snips: draft.snips,
    markers: draft.markers,
    flags: flagsFromDto(draft.freeFile?.payload.flags),
    workStopMs: draft.freeFile?.payload.work_stop_ms ?? null,
    completedAt: draft.freeFile?.payload.completed_at ?? null,
    // Autosave files don't store lanes — repack so snips never stack on
    // one lane. Custom categories are global settings: merge, don't wipe.
    snipLanes: packLanes(draft.snips, draft.snipLanes),
    customCategories: mergeCustomCategories(draft),
    groups,
    imdbUrl,
    authorshipHistory,
    aspectRatio,
    movieTitle: meta?.movie_title ?? null,
    movieYear: meta?.movie_year ?? null,
    mapsFiltered: meta?.maps_filtered ?? null,
    mapsUnfiltered: meta?.maps_unfiltered ?? null,
    movieDirector: meta?.movie_director ?? null,
    movieStars: meta?.movie_stars ?? [],
    moviePlot: meta?.movie_plot ?? null,
    imdbRating: meta?.imdb_rating ?? null,
    imdbId: meta?.imdb_id ?? null,
    agendaNotice: meta?.agenda_notice ?? null,
    profileAuthor: meta?.author ?? null,
    subtitleAllows: draft.freeFile?.payload.subtitle_allows ?? [],
    selectedSnipId: null,
    selectedSnipIds: [],
    past: [],
    future: [],
  });
  // Push the aspect override to libmpv. Empty string clears (uses native).
  if (aspectRatio.length > 0) {
    void playback.setAspectRatio(aspectRatio).catch(() => {});
  }

  // Defer the out-of-bounds check until libmpv has reported duration.
  const start = Date.now();
  const check = () => {
    if (useAppStore.getState().currentFile !== selected) return;
    const dur = useAppStore.getState().duration;
    if (dur > 0) {
      const limitMs = dur * 1000;
      const outOfBounds = draft.snips.filter((s) => s.end_ms > limitMs + 50).length;
      if (outOfBounds > 0) {
        useAppStore
          .getState()
          .showToast(
            `Restored draft has ${outOfBounds} snip${outOfBounds === 1 ? "" : "s"} ` +
              `past this video's duration. Was the draft made against a different cut?`,
            "warn",
            10_000,
          );
      }
      return;
    }
    if (Date.now() - start > 15_000) return; // give up
    setTimeout(check, 250);
  };
  setTimeout(check, 500);
}

// ── Profiles downloaded from the FVP Hub ─────────────────────────────
//
// A profile the user just downloaded with "Download & use" (or an
// "Open in FVP" link) is turned on even when the folder scan rates it
// below "exact" — the user chose it for this video. If the scan doesn't
// list it at all (its fingerprint doesn't fit this copy), it's added the
// way "Load .free file…" adds one.

let pendingActivation: { video: string; free: string } | null = null;

const samePath = (a: string, b: string) =>
  a.replace(/\\/g, "/").toLowerCase() === b.replace(/\\/g, "/").toLowerCase();

async function withPendingActivation(
  video: string,
  detected: DetectedProfile[],
): Promise<DetectedProfile[]> {
  const p = pendingActivation;
  if (!p || !samePath(p.video, video)) return detected;
  pendingActivation = null;
  if (detected.some((d) => samePath(d.path, p.free))) {
    return detected.map((d) => (samePath(d.path, p.free) ? { ...d, active: true } : d));
  }
  try {
    const profile = await profileIpc.loadProfile(p.free);
    return [
      ...detected,
      { path: p.free, profile, score: { quality: "soft", reasons: ["downloaded from the FVP Hub"] }, active: true },
    ];
  } catch (err) {
    console.warn("[fvp:hub] downloaded profile could not be loaded:", err);
    return detected;
  }
}

/**
 * Use a `.free` just saved beside `video`: rescan the video's profiles
 * (the normal scan) and turn this one on. Opens the video first when it
 * isn't the one playing.
 */
export async function applyDownloadedProfile(video: string, free: string): Promise<void> {
  pendingActivation = { video, free };
  const state = useAppStore.getState();
  if (!state.currentFile || !samePath(state.currentFile, video)) {
    await openVideoPath(video);
    return;
  }
  try {
    const matches = await profileIpc.scanFolderForProfiles(video);
    const detected = await withPendingActivation(video, withAutoActive(matches));
    if (useAppStore.getState().currentFile === state.currentFile) {
      useAppStore.setState({ detectedProfiles: detected, profileScanPending: false });
      const { evaluateSafetyBanner } = await import("./safetyBanner");
      evaluateSafetyBanner({ afterScan: true });
    }
  } catch (err) {
    pendingActivation = null;
    console.error("[fvp:hub] rescan after download FAILED:", err);
  }
  // The Library's "has profile" icon.
  void libraryIpc.refreshProfileStatus(video).catch(() => {});
}
