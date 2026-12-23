import { useEffect, useMemo } from "react";
import { useAppStore } from "../state/appStore";
import { audioReplaceEngine } from "../utils/audioReplaceEngine";
import type { Snip } from "../ipc/types";
import { isPositionValid } from "./useMpvEventBridge";

/** Snips in play right now: Creator → the working draft; Player → every
 *  active detected profile. Mirrors useProfileApplication. */
function activeSnips(): Snip[] {
  const s = useAppStore.getState();
  if (s.mode === "creator") return s.snips;
  if (s.mode === "player") {
    return s.detectedProfiles.filter((p) => p.active).flatMap((p) => p.profile.payload.snips);
  }
  return [];
}

/** Higher-priority actions that override an audio replacement. */
const OVERRIDES = new Set(["skip", "freeze_frame", "silence", "beep"]);

/**
 * Drives the audio-replace engine: pre-renders replacement clips whenever
 * the snip set / file changes, and ticks the engine every frame.
 */
export function useAudioReplaceEngine() {
  const currentFile = useAppStore((s) => s.currentFile);
  const duration = useAppStore((s) => s.duration);
  const mode = useAppStore((s) => s.mode);
  const creatorSnips = useAppStore((s) => s.snips);
  const detected = useAppStore((s) => s.detectedProfiles);

  // Signature of the audio-replace work so re-renders don't re-prepare.
  const signature = useMemo(() => {
    const all = activeSnips();
    if (!all.some((x) => x.action.type === "audio_replace")) return "none";
    // Include every snip's range: moving a NEIGHBOURING snip can change
    // whether (and how) an audio-replace source fits.
    return JSON.stringify(
      all.map((x) => (x.action.type === "audio_replace" ? [x.id, x.start_ms, x.end_ms, x.action] : [x.start_ms, x.end_ms])),
    );
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [mode, creatorSnips, detected]);

  // File change → drop clips, restore full volume.
  useEffect(() => {
    audioReplaceEngine.reset();
  }, [currentFile]);

  // Prepare (debounced) whenever the audio-replace snips change.
  useEffect(() => {
    if (!currentFile || duration <= 0) return;
    const t = window.setTimeout(() => {
      const all = activeSnips();
      const ar = all.filter((x) => x.action.type === "audio_replace");
      void audioReplaceEngine.prepare(ar, all, currentFile, duration);
    }, 400);
    return () => window.clearTimeout(t);
  }, [signature, currentFile, duration]);

  // Per-frame tick — only while it can matter (audio-replace snips present
  // and playing). Otherwise one last tick (stops any clip, restores the
  // duck) and the loop sleeps until the store changes; a perpetual rAF kept
  // the WebView compositing at 60 fps even with nothing loaded.
  useEffect(() => {
    let raf = 0;
    let sleeping = false;
    let disposed = false;
    let lastPassAt = performance.now();
    /** One engine pass. True = keep ticking (audio-replace snips + playing). */
    const pass = (): boolean => {
      lastPassAt = performance.now();
      const s = useAppStore.getState();
      const all = s.currentFile && s.abToggleOn ? activeSnips() : [];
      const ar = all.filter((x) => x.action.type === "audio_replace");
      const posMs = s.position * 1000;
      const suppressed = all.some(
        (x) => OVERRIDES.has(x.action.type) && posMs >= x.start_ms && posMs < x.end_ms,
      );
      // New file loading: the stored position is the previous file's —
      // treat as not playing until its first time-pos arrives.
      const valid = isPositionValid();
      audioReplaceEngine.tick({
        snips: ar,
        posS: s.position,
        playing: s.playing && valid,
        speed: s.playbackSpeed,
        volume: s.volume,
        muted: s.muted,
        suppressed,
      });
      return ar.length > 0 && s.playing;
    };
    const sleep = () => {
      sleeping = true;
      watchdog?.postMessage(false);
    };
    const loop = () => {
      if (disposed) return;
      if (!pass()) {
        sleep();
        return;
      }
      raf = requestAnimationFrame(loop);
    };
    const wake = () => {
      sleeping = false;
      watchdog?.postMessage(true);
      cancelAnimationFrame(raf);
      raf = requestAnimationFrame(loop);
    };
    // Background fallback, same as the Apply Engine's: rAF stops while the
    // window is minimized but the movie keeps playing, so a worker timer
    // (not throttled in the background) runs a pass whenever rAF hasn't
    // for 60 ms. It ticks only while the loop is awake.
    let watchdog: Worker | null = null;
    let watchdogUrl: string | null = null;
    try {
      watchdogUrl = URL.createObjectURL(
        new Blob(
          [
            "let t = null; onmessage = (e) => { if (e.data && t === null) t = setInterval(() => postMessage(0), 50); else if (!e.data && t !== null) { clearInterval(t); t = null; } };",
          ],
          { type: "text/javascript" },
        ),
      );
      watchdog = new Worker(watchdogUrl);
      watchdog.onmessage = () => {
        if (sleeping || disposed) return;
        if (performance.now() - lastPassAt > 60 && !pass()) sleep();
      };
    } catch (err) {
      console.warn("[fvp:audio-replace] background watchdog unavailable:", err);
    }
    const unsubscribe = useAppStore.subscribe((s, p) => {
      if (!sleeping) return;
      if (
        s.playing !== p.playing ||
        s.currentFile !== p.currentFile ||
        s.abToggleOn !== p.abToggleOn ||
        s.mode !== p.mode ||
        s.snips !== p.snips ||
        s.detectedProfiles !== p.detectedProfiles
      ) {
        wake();
      }
    });
    wake();
    return () => {
      disposed = true;
      unsubscribe();
      cancelAnimationFrame(raf);
      watchdog?.terminate();
      if (watchdogUrl) URL.revokeObjectURL(watchdogUrl);
      audioReplaceEngine.reset();
    };
  }, []);
}
