import { useEffect } from "react";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";
import { useAppStore } from "../state/appStore";
import { playback } from "../ipc";

interface MpvPropertyEvent {
  name: string;
  value: number | boolean | string | null;
}

// ── Per-file "position valid" flag ───────────────────────────────────
// `state.position` keeps the last value libmpv reported. When a file ends /
// a new one starts that value belongs to the OLD file until the new file's
// first time-pos arrives, so the Apply Engine must not act on it. The
// backend sends `mpv-file-reset` on START_FILE / END_FILE; the flag turns
// true again on the next real time-pos.
let positionValid = true;
/** An open was started: ignore time-pos / duration until its START_FILE
 *  (until then libmpv still reports the previous file). */
let awaitingStart = false;
let awaitingSince = 0;
/** Safety valve: never wait for a START_FILE longer than this. */
const AWAIT_START_MAX_MS = 15_000;
/** Latest eof-reached value (for the queue after a seek-bar scrub). */
let eofReached = false;

/** True once libmpv has reported a time-pos for the current file. */
export function isPositionValid(): boolean {
  return positionValid;
}

/** Latest `eof-reached` reported by libmpv. */
export function isEofReached(): boolean {
  return eofReached;
}

/** True from the start of an open until its file became `currentFile`
 *  (or the open failed): positions seen meanwhile may be the NEW file's
 *  while `currentFile` still names the old one. */
let fileChangePending = false;

/** Called by openVideoPath before asking libmpv to load a new file. */
export function beginFileChange(): void {
  positionValid = false;
  awaitingStart = true;
  awaitingSince = performance.now();
  fileChangePending = true;
}

/** The open failed before libmpv started it: the old file (if any) is
 *  still playing and its position is valid again. */
export function cancelFileChange(): void {
  awaitingStart = false;
  positionValid = true;
  fileChangePending = false;
}

/** The opened file is now `currentFile`. */
export function commitFileChange(): void {
  fileChangePending = false;
}

/** See `fileChangePending`. */
export function isFileChangePending(): boolean {
  return fileChangePending;
}

function stillAwaitingStart(): boolean {
  if (awaitingStart && performance.now() - awaitingSince > AWAIT_START_MAX_MS) {
    awaitingStart = false;
  }
  return awaitingStart;
}

/**
 * Event-driven replacement for the old 100ms polling.
 *
 * Listens for `mpv-property` Tauri events pushed from the backend whenever
 * libmpv reports a property change (~60 Hz for time-pos during playback).
 * Updates the Zustand store in place. The frontend's `state.position` is now
 * ground truth at libmpv's frame cadence — no polling lag, no interpolation
 * estimates.
 *
 * Also performs a one-shot `get_state` on mount so the initial snapshot is
 * populated even before the first event fires.
 */
export function useMpvEventBridge() {
  useEffect(() => {
    let unlisten: UnlistenFn | null = null;
    let cancelled = false;

    // One-shot bootstrap so we have non-zero state on first paint.
    void playback
      .getState()
      .then((s) => {
        if (cancelled) return;
        useAppStore.setState({
          position: s.position,
          duration: s.duration,
          playing: !s.paused,
          volume: s.volume,
          muted: s.muted,
          playbackSpeed: s.speed,
        });
      })
      .catch(() => {});

    // File started / ended: the stored position no longer describes the
    // loaded file. The engine waits for the next real time-pos.
    let unlistenReset: UnlistenFn | null = null;
    void listen<{ reason: string }>("mpv-file-reset", (e) => {
      positionValid = false;
      eofReached = false;
      if (e.payload.reason === "start") awaitingStart = false;
    }).then((fn) => {
      if (cancelled) fn();
      else unlistenReset = fn;
    });

    void listen<MpvPropertyEvent>("mpv-property", (e) => {
      const { name, value } = e.payload;
      // End-of-file → hand off to the queue (auto-advance / repeat). Kept
      // out of the setState reducer below because it loads a new file.
      if (name === "eof-reached") {
        eofReached = value === true;
        if (value === true) {
          void import("../utils/queue").then((m) => m.onQueueEof());
        }
        return;
      }
      // Still the previous file's values (open requested, not started yet).
      if ((name === "time-pos" || name === "duration") && stillAwaitingStart()) return;
      if (name === "time-pos" && typeof value === "number") positionValid = true;
      useAppStore.setState((prev) => {
        switch (name) {
          case "time-pos": {
            if (typeof value !== "number") return {};
            const updates: Partial<typeof prev> = { position: value };
            // Lift loading overlay once libmpv reports real playback (a frame
            // has been rendered, indicated by a non-zero position with a file
            // loaded). Previously gated on `has_file`; here we use the position
            // as a strong-enough signal — `idle-active` also fires separately.
            if (prev.loading && value > 0.04) {
              updates.loading = false;
            }
            return updates;
          }
          case "duration":
            return typeof value === "number" ? { duration: value } : {};
          case "pause":
            if (typeof value !== "boolean") return {};
            // Pause → Play transition: re-check the safety banner. The
            // banner has its own dedup so frequent toggles won't spam it.
            if (value === false && prev.playing === false) {
              void import("../utils/safetyBanner").then(
                ({ evaluateSafetyBanner }) => evaluateSafetyBanner(),
              );
            }
            return { playing: !value };
          case "speed":
            return typeof value === "number" ? { playbackSpeed: value } : {};
          case "volume":
            return typeof value === "number" ? { volume: value } : {};
          case "mute":
            return typeof value === "boolean" ? { muted: value } : {};
          case "idle-active": {
            if (typeof value !== "boolean") return {};
            if (value && prev.loading) {
              // idle == true with loading flag set means file failed or was
              // closed; clear loading to release the overlay.
              return { loading: false };
            }
            return {};
          }
          case "play-direction": {
            if (typeof value !== "string") return {};
            if (value === "forward" || value === "backward") {
              return { playDirection: value };
            }
            return {};
          }
          default:
            return {};
        }
      });
    }).then((fn) => {
      if (cancelled) {
        fn();
      } else {
        unlisten = fn;
      }
    });

    return () => {
      cancelled = true;
      if (unlisten) unlisten();
      unlistenReset?.();
    };
  }, []);

  // NAS-dropout auto-recovery status (backend reloads the file in place).
  useEffect(() => {
    let off: UnlistenFn | null = null;
    let cancelled = false;
    void listen<{ state: string; message: string }>("playback:stream-recovery", (e) => {
      const { state, message } = e.payload;
      const kind = state === "failed" ? "error" : "info";
      const ms = state === "waiting" ? 300000 : state === "reloading" ? 15000 : 5000;
      useAppStore.getState().showToast(message, kind, ms);
    }).then((fn) => {
      if (cancelled) fn();
      else off = fn;
    });
    return () => {
      cancelled = true;
      off?.();
    };
  }, []);

  // First frame presented (or no video track) → lift the black cover.
  useEffect(() => {
    let off: UnlistenFn | null = null;
    let cancelled = false;
    // The watcher is event-driven now and can report the first frame very
    // soon after loadfile — possibly before openFileFlow has stored
    // currentFile. Remember such an early report and apply it when
    // currentFile catches up (cleared whenever a new open resets videoReady).
    let earlyReadyPath: string | null = null;
    const unsub = useAppStore.subscribe((s, p) => {
      if (p.videoReady && !s.videoReady) earlyReadyPath = null;
      if (earlyReadyPath && s.currentFile === earlyReadyPath && !s.videoReady) {
        earlyReadyPath = null;
        useAppStore.setState({ videoReady: true });
      }
    });
    void listen<{ path: string; hasVideo: boolean }>("playback:video-ready", (e) => {
      if (useAppStore.getState().currentFile === e.payload.path) {
        earlyReadyPath = null;
        useAppStore.setState({ videoReady: true });
      } else {
        earlyReadyPath = e.payload.path;
      }
    }).then((fn) => {
      if (cancelled) fn();
      else off = fn;
    });
    return () => {
      cancelled = true;
      unsub();
      off?.();
    };
  }, []);
}
