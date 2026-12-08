import { useEffect, useMemo } from "react";
import { useAppStore } from "../state/appStore";
import { audioReplaceEngine } from "../utils/audioReplaceEngine";
import type { Snip } from "../ipc/types";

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
    const loop = () => {
      const s = useAppStore.getState();
      const all = s.currentFile && s.abToggleOn ? activeSnips() : [];
      const ar = all.filter((x) => x.action.type === "audio_replace");
      const posMs = s.position * 1000;
      const suppressed = all.some(
        (x) => OVERRIDES.has(x.action.type) && posMs >= x.start_ms && posMs < x.end_ms,
      );
      audioReplaceEngine.tick({
        snips: ar,
        posS: s.position,
        playing: s.playing,
        speed: s.playbackSpeed,
        volume: s.volume,
        muted: s.muted,
        suppressed,
      });
      if (ar.length === 0 || !s.playing) {
        sleeping = true;
        return;
      }
      raf = requestAnimationFrame(loop);
    };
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
        sleeping = false;
        raf = requestAnimationFrame(loop);
      }
    });
    raf = requestAnimationFrame(loop);
    return () => {
      unsubscribe();
      cancelAnimationFrame(raf);
      audioReplaceEngine.reset();
    };
  }, []);
}
