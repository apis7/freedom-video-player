import { useEffect, useRef } from "react";
import { useAppStore } from "../state/appStore";
import { playback } from "../ipc";
import { recentlyNavigated } from "../utils/navGuard";
import { beepPlayer } from "../utils/beepPlayer";
import { audioReplaceEngine } from "../utils/audioReplaceEngine";
import { skipXfadeEngine } from "../utils/skipXfadeEngine";
import { skipChainEnd } from "../utils/skipChain";
import { MAX_BEEP_DURATION_MS } from "../ipc/types";
import { isPositionValid } from "./useMpvEventBridge";
import type { Snip, SnipAction } from "../ipc/types";

// With event-driven position updates (useMpvEventBridge), state.position is
// now fresh at libmpv's frame cadence (~16ms). The remaining latency we need
// to compensate for is just the IPC round-trip on the action itself. These
// are WALL-CLOCK budgets: at 2× speed the movie covers twice as much media
// time in them, so they're scaled by the playback speed (see tickBody).
const LATENCY_BUDGET_MS = 20;
const FREEZE_LATENCY_MS = 80;
/** While minimized rAF stops; the watchdog worker runs a pass whenever the
 *  engine hasn't run for this long (one per 50 ms worker tick). */
const WATCHDOG_IDLE_MS = 60;

function actionPriority(a: SnipAction): number {
  switch (a.type) {
    case "skip":
      return 5;
    case "freeze_frame":
      return 4;
    case "silence":
      return 3;
    case "beep":
      return 2;
    case "audio_replace":
    case "mute_dialogue":
    case "audio_blur":
    case "crop_video":
      return 1;
  }
}

/**
 * Apply Engine — rAF tick that watches the playhead (read straight from
 * state.position, which is push-updated by useMpvEventBridge) and applies
 * Skip / Silence / Freeze-frame at the right snip boundaries.
 *
 * Skip only fires while playing AND when the user isn't actively navigating.
 * Freeze pre-triggers with a larger lookahead so the screenshot capture
 * completes before the snip starts. Audio-replace is a no-op for now.
 */
/** Upper bound on a Skip snip's audio fade (a profile can't ask for more). */
const MAX_SKIP_FADE_MS = 10_000;

export function useProfileApplication() {
  const ownership = useRef<{
    mutedByUs: boolean;
    lastSkipFromMs: number | null;
    freezeSnipId: string | null;
    prevPlaying: boolean;
    /** Track the currently-winning snip so we log enter/exit transitions
     *  exactly once (not on every rAF tick while inside the snip). */
    activeSnipId: string | null;
    /** When non-null, the Beep oscillator is running for this snip. We
     *  stop the oscillator + unmute libmpv when exiting the snip window. */
    beepSnipId: string | null;
    /** Volume-gain (dB) currently applied for a Skip audio fade; null
     *  when the gain is untouched. */
    fadeDb: number | null;
    /** Freeze-frame snip whose screenshot failed. Not retried until the
     *  playhead leaves that snip (otherwise every frame retries, ~60/s). */
    freezeFailedId: string | null;
  }>({
    mutedByUs: false,
    lastSkipFromMs: null,
    freezeSnipId: null,
    prevPlaying: false,
    activeSnipId: null,
    beepSnipId: null,
    fadeDb: null,
    freezeFailedId: null,
  });

  useEffect(() => {
    let frame = 0;
    let disposed = false;
    let running = false;
    let lastStepAt = performance.now();
    // Idle handling (benchmark finding 7): the engine used to request an
    // animation frame forever, which kept the WebView compositing at 60 fps
    // (4-5 % of a core) with nothing loaded. Now it runs every frame only
    // while something can need it (playing with snips, or cleaning up our
    // own mute / freeze / fade); otherwise it sleeps and is woken by the
    // store changes that matter (play/pause, seek, file, snips, profiles,
    // A/B toggle, mode, mute).
    let sleeping = false;
    /** Something relevant changed since the current pass started. */
    let changedSinceStep = false;
    /** The last pass cared about position (snips present / state owned). */
    let wantsPosition = true;

    const ownsSomething = () => {
      const own = ownership.current;
      return (
        own.mutedByUs ||
        own.freezeSnipId !== null ||
        own.beepSnipId !== null ||
        own.fadeDb !== null ||
        own.activeSnipId !== null ||
        own.lastSkipFromMs !== null
      );
    };
    const hasSnips = (s: ReturnType<typeof useAppStore.getState>) =>
      s.mode === "creator"
        ? s.snips.length > 0
        : s.mode === "player" && s.detectedProfiles.some((p) => p.active && p.profile.payload.snips.length > 0);

    // One engine pass. `running` stops a second pass starting while the
    // first is still awaiting an IPC call.
    const step = () => {
      if (running || disposed) return;
      running = true;
      changedSinceStep = false;
      lastStepAt = performance.now();
      void tick().finally(() => {
        running = false;
      });
    };
    const setWatchdog = (on: boolean) => watchdog?.postMessage(on);
    const wake = () => {
      if (disposed) return;
      sleeping = false;
      setWatchdog(true);
      cancelAnimationFrame(frame);
      frame = requestAnimationFrame(step);
    };
    /** Called at the end of every pass: next frame, or sleep. */
    const schedule = () => {
      if (disposed) return;
      const s = useAppStore.getState();
      wantsPosition = hasSnips(s) || ownsSomething();
      const continuous = s.playing && !!s.currentFile && wantsPosition;
      if (continuous || changedSinceStep) {
        wake();
        return;
      }
      sleeping = true;
      setWatchdog(false);
    };
    // Watchdog. requestAnimationFrame stops firing while the window is
    // minimized or fully covered — but the movie's audio keeps playing,
    // so silence / skip snips would stop being applied. A worker timer
    // is not throttled in the background: on every 50 ms tick, if rAF
    // hasn't run a pass for WATCHDOG_IDLE_MS, it runs one (~20 per second
    // while hidden; ≤ ~50 ms late instead of the old ~250 ms). The worker
    // ticks only while the engine is awake (postMessage(true/false)).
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
        if (sleeping) return;
        const idle = performance.now() - lastStepAt;
        // A pass stuck on an IPC call for 5 s is abandoned so the engine
        // can never stall for good.
        if (running && idle > 5000) running = false;
        if (idle > WATCHDOG_IDLE_MS) step();
      };
    } catch (err) {
      console.warn("[fvp:engine] background watchdog unavailable:", err);
    }

    const unsubscribe = useAppStore.subscribe((s, p) => {
      const relevant =
        s.playing !== p.playing ||
        s.currentFile !== p.currentFile ||
        s.abToggleOn !== p.abToggleOn ||
        s.agendaPlaying !== p.agendaPlaying ||
        s.mode !== p.mode ||
        s.snips !== p.snips ||
        s.detectedProfiles !== p.detectedProfiles ||
        s.muted !== p.muted ||
        s.audioOverlayActive !== p.audioOverlayActive ||
        (wantsPosition && s.position !== p.position);
      if (!relevant) return;
      changedSinceStep = true;
      if (sleeping) wake();
    });

    const restore = async () => {
      const own = ownership.current;
      if (own.beepSnipId) {
        beepPlayer.stop();
        own.beepSnipId = null;
      }
      if (own.mutedByUs) {
        try { await playback.setMuted(false); } catch {}
        own.mutedByUs = false;
      }
      if (own.freezeSnipId) {
        useAppStore.setState({ freezeFrameSrc: null });
        own.freezeSnipId = null;
      }
      if (own.fadeDb !== null) {
        void playback.setVolumeGain(0).catch(() => {});
        own.fadeDb = null;
      }
      own.lastSkipFromMs = null;
      own.activeSnipId = null;
      skipXfadeEngine.cancel();
    };

    // A throw inside a pass must not kill the engine: the pass ends without
    // reaching schedule() and only the slow watchdog would run it again.
    // Each distinct error is logged once, not every frame.
    const loggedErrors = new Set<string>();
    const tick = async () => {
      try {
        await tickBody();
      } catch (err) {
        const msg = err instanceof Error ? `${err.message}
${err.stack ?? ""}` : String(err);
        if (!loggedErrors.has(msg) && loggedErrors.size < 50) {
          loggedErrors.add(msg);
          console.error("[fvp:engine] pass failed (engine keeps running):", err);
        }
        schedule();
      }
    };

    const tickBody = async () => {
      const state = useAppStore.getState();
      // state.position is push-fresh; no rAF projection / speed compensation
      // needed — what we read here is what libmpv reported on its last frame.
      const currentMs = state.position * 1000;
      // Lookahead in MEDIA time: the wall-clock budget × playback speed.
      const speed =
        Number.isFinite(state.playbackSpeed) && state.playbackSpeed > 0 ? state.playbackSpeed : 1;
      const probeMs = currentMs + (state.playing ? LATENCY_BUDGET_MS * speed : 0);
      const freezeProbeMs = currentMs + (state.playing ? FREEZE_LATENCY_MS * speed : 0);

      const playingJustStarted = !ownership.current.prevPlaying && state.playing;
      const playingJustStopped = ownership.current.prevPlaying && !state.playing;
      ownership.current.prevPlaying = state.playing;
      if (playingJustStarted) {
        console.log(`[fvp:engine] ▶ PLAY at ${currentMs.toFixed(0)}ms`);
        ownership.current.lastSkipFromMs = null;
      }
      if (playingJustStopped) {
        console.log(`[fvp:engine] ⏸ PAUSE at ${currentMs.toFixed(0)}ms`);
      }


      // Agenda Notice plays the movie's own music cue — never filter it.
      if (!state.currentFile || !state.abToggleOn || state.agendaPlaying) {
        if (
          ownership.current.mutedByUs ||
          ownership.current.freezeSnipId ||
          ownership.current.fadeDb !== null ||
          ownership.current.lastSkipFromMs !== null
        ) {
          await restore();
        }
        schedule();
        return;
      }

      // A new file is loading (or just started): state.position may still be
      // the previous file's. Hold everything until libmpv reports the new
      // file's first time-pos (the store change wakes the engine).
      if (!isPositionValid()) {
        schedule();
        return;
      }

      let activeSnips: Snip[] = [];
      if (state.mode === "creator") {
        activeSnips = state.snips;
      } else if (state.mode === "player") {
        for (const p of state.detectedProfiles) {
          if (p.active) activeSnips = activeSnips.concat(p.profile.payload.snips);
        }
      }

      // A failed freeze screenshot is retried only after the playhead has
      // left that snip.
      if (ownership.current.freezeFailedId) {
        const failedId = ownership.current.freezeFailedId;
        const stillIn = activeSnips.some(
          (s) => s.id === failedId && freezeProbeMs >= s.start_ms && currentMs < s.end_ms,
        );
        if (!stillIn) ownership.current.freezeFailedId = null;
      }

      // ── Skip audio fade ──
      // A Skip snip with fade_ms softens its cut: the audio fades out over
      // the half-fade just BEFORE the snip, stays silent across the jump,
      // and fades back in over the half-fade just AFTER it. Uses mpv's
      // volume-gain, so the user's volume setting and slider don't move.
      {
        let level = 1;
        if (state.playing) {
          for (const s of activeSnips) {
            // xfade_audio is the other style (skipXfadeEngine) and wins.
            if (s.action.type !== "skip" || s.action.xfade_audio) continue;
            const half = Math.min(MAX_SKIP_FADE_MS, s.action.fade_ms ?? 0) / 2;
            if (half <= 0) continue;
            let l = 1;
            if (probeMs >= s.start_ms - half && probeMs < s.start_ms) {
              l = (s.start_ms - probeMs) / half;
            } else if (probeMs >= s.start_ms && currentMs < s.end_ms) {
              l = 0;
            } else if (currentMs >= s.end_ms && currentMs < s.end_ms + half) {
              l = (currentMs - s.end_ms) / half;
            }
            if (l < level) level = l;
          }
        }
        const own = ownership.current;
        if (level >= 1) {
          if (own.fadeDb !== null) {
            void playback.setVolumeGain(0).catch(() => {});
            own.fadeDb = null;
          }
        } else {
          const db = Math.max(-60, 20 * Math.log10(Math.max(level, 0.001)));
          if (own.fadeDb === null || Math.abs(db - own.fadeDb) >= 0.5) {
            void playback.setVolumeGain(db).catch(() => {});
            own.fadeDb = db;
          }
        }
      }

      // Freeze pre-trigger (larger lookahead for screenshot capture).
      if (activeSnips.length > 0) {
        const upcomingFreeze = activeSnips.find(
          (s) =>
            s.action.type === "freeze_frame" &&
            freezeProbeMs >= s.start_ms &&
            freezeProbeMs < s.end_ms,
        );
        const skipOverrides =
          upcomingFreeze &&
          activeSnips.some(
            (s) =>
              s.action.type === "skip" &&
              freezeProbeMs >= s.start_ms &&
              freezeProbeMs < s.end_ms,
          );
        if (
          upcomingFreeze &&
          !skipOverrides &&
          ownership.current.freezeSnipId !== upcomingFreeze.id &&
          ownership.current.freezeFailedId !== upcomingFreeze.id
        ) {
          if (ownership.current.freezeSnipId) {
            useAppStore.setState({ freezeFrameSrc: null });
          }
          ownership.current.freezeSnipId = upcomingFreeze.id;
          const targetId = upcomingFreeze.id;
          playback
            .screenshot()
            .then((src) => {
              if (ownership.current.freezeSnipId === targetId) {
                useAppStore.setState({ freezeFrameSrc: src });
              }
            })
            .catch((err) => {
              console.warn(`[fvp:engine] 🖼 FREEZE pre-capture failed for snip ${targetId}:`, err);
              ownership.current.freezeFailedId = targetId;
              if (ownership.current.freezeSnipId === targetId) {
                ownership.current.freezeSnipId = null;
              }
            });
        }
      }

      if (activeSnips.length === 0) {
        if (
          ownership.current.mutedByUs ||
          ownership.current.freezeSnipId !== null
        ) {
          await restore();
        }
        schedule();
        return;
      }

      // The lookahead applies to snip STARTS only. Using it for the end
      // too released a Silence ~20 ms (× speed) early — audible leaks.
      const containing = activeSnips.filter(
        (s) => probeMs >= s.start_ms && currentMs < s.end_ms,
      );

      if (containing.length === 0) {
        // Exit-snip transition.
        if (ownership.current.activeSnipId) {
          console.log(
            `[fvp:engine] ⬅ EXIT snip ${ownership.current.activeSnipId} at ${currentMs.toFixed(0)}ms`,
          );
          ownership.current.activeSnipId = null;
        }
        if (ownership.current.beepSnipId) {
          beepPlayer.stop();
          ownership.current.beepSnipId = null;
        }
        if (ownership.current.mutedByUs) {
          try { await playback.setMuted(false); } catch {}
          ownership.current.mutedByUs = false;
        }
        if (ownership.current.freezeSnipId) {
          const stillFreezing = activeSnips.some(
            (s) =>
              s.id === ownership.current.freezeSnipId &&
              freezeProbeMs >= s.start_ms &&
              freezeProbeMs < s.end_ms,
          );
          if (!stillFreezing) {
            useAppStore.setState({ freezeFrameSrc: null });
            ownership.current.freezeSnipId = null;
          }
        }
        ownership.current.lastSkipFromMs = null;
        schedule();
        return;
      }

      const winner = containing.reduce((best, s) =>
        actionPriority(s.action) > actionPriority(best.action) ? s : best,
      );

      // Enter-snip / winner-change transition: log exactly once per change
      // with a clear description of what's happening to VIDEO and AUDIO.
      if (ownership.current.activeSnipId !== winner.id) {
        const prev = ownership.current.activeSnipId;
        const a = winner.action;
        const len = winner.end_ms - winner.start_ms;
        const head = `[fvp:engine] ➡ ENTER snip ${winner.id} at ${currentMs.toFixed(0)}ms ` +
          `[${winner.start_ms}-${winner.end_ms}ms, ${len}ms, action=${a.type}]`;
        let what: string;
        switch (a.type) {
          case "skip":
            what = "VIDEO: jump past to end • AUDIO: skipped along with video";
            break;
          case "silence":
            what = "VIDEO: plays through normally • AUDIO: muted for duration";
            break;
          case "freeze_frame":
            what = "VIDEO: hold last frame as still image • AUDIO: plays through normally";
            break;
          case "audio_replace":
            if (audioReplaceEngine.handles(winner.id)) {
              what =
                `VIDEO: plays through normally • AUDIO: replacement clip ` +
                `(from_${a.from_before ? "before" : "after"}, offset=${a.offset_ms}ms, xfade=${a.crossfade_ms}ms)`;
            } else {
              what =
                `VIDEO: jump past to end (clip ${audioReplaceEngine.status(winner.id)} — Skip fallback) • ` +
                "AUDIO: skipped along with video";
            }
            break;
          case "beep":
            what =
              `VIDEO: plays through normally • AUDIO: muted + ${a.freq_hz}Hz sine ` +
              `overlay @ ${a.level_db}dB (capped at ${MAX_BEEP_DURATION_MS}ms if snip is longer)`;
            break;
          case "mute_dialogue":
            what = state.audioOverlayActive
              ? `VIDEO: plays through normally • AUDIO: libmpv overlay attempting dialogue removal (mode=${a.mode}, intensity=${a.intensity})`
              : "VIDEO: plays through normally • AUDIO: muted (overlay off — silence fallback)";
            break;
          case "audio_blur":
            what = state.audioOverlayActive
              ? `VIDEO: plays through normally • AUDIO: libmpv overlay blurring (mode=${a.mode}, intensity=${a.intensity})`
              : "VIDEO: plays through normally • AUDIO: muted (overlay off — silence fallback)";
            break;
          case "crop_video":
            what = `VIDEO: cropped ${(a.w_pct * 100).toFixed(0)}%×${(a.h_pct * 100).toFixed(0)}% at (${(a.x_pct * 100).toFixed(0)}%, ${(a.y_pct * 100).toFixed(0)}%), zoom-to-fit • AUDIO: plays through normally`;
            break;
        }
        console.log(`${head}\n            ${what}${prev ? ` (was in snip ${prev})` : ""}`);
        ownership.current.activeSnipId = winner.id;
      }

      // ── Skip ──
      if (winner.action.type === "skip") {
        // Stop any active beep — skip jumps past, no audio overlay needed.
        if (ownership.current.beepSnipId) {
          beepPlayer.stop();
          ownership.current.beepSnipId = null;
        }
        if (state.playing && !recentlyNavigated()) {
          const skips = containing.filter((s) => s.action.type === "skip");
          // Take a chain of touching / overlapping skips in one jump.
          const endMs = skipChainEnd(activeSnips, Math.max(...skips.map((s) => s.end_ms)));
          const skipStart = Math.min(...skips.map((s) => s.start_ms));
          if (ownership.current.lastSkipFromMs !== skipStart) {
            // Crossfade style: start the outgoing tail + mpv fade-in BEFORE
            // the seek (never delays the jump; falls back to a plain skip
            // when the clip isn't ready). The engine decides from merged
            // skip spans, so an overlapping flagged skip counts too.
            const xfade = skipXfadeEngine.fire(currentMs);
            console.log(
              `[fvp:engine] 🎬 SKIP fired: seek ${currentMs.toFixed(0)}ms → ${endMs}ms ` +
                `(jumped ${(endMs - currentMs).toFixed(0)}ms forward)${xfade ? " with audio crossfade" : ""}`,
            );
            try {
              await playback.seek(endMs / 1000);
              ownership.current.lastSkipFromMs = skipStart;
            } catch (err) {
              // Not marked done — retried on the next frame, so a failed
              // seek can't let the snip play through.
              console.warn("[fvp:engine] skip seek failed — retrying:", err);
            }
          }
        }
        if (ownership.current.mutedByUs) {
          try { await playback.setMuted(false); } catch {}
          ownership.current.mutedByUs = false;
        }
        if (ownership.current.freezeSnipId) {
          useAppStore.setState({ freezeFrameSrc: null });
          ownership.current.freezeSnipId = null;
        }
        schedule();
        return;
      }

      ownership.current.lastSkipFromMs = null;

      // ── Freeze-frame (winner) ──
      if (winner.action.type === "freeze_frame") {
        if (
          ownership.current.freezeSnipId !== winner.id &&
          ownership.current.freezeFailedId !== winner.id
        ) {
          if (ownership.current.freezeSnipId) {
            useAppStore.setState({ freezeFrameSrc: null });
          }
          ownership.current.freezeSnipId = winner.id;
          const targetId = winner.id;
          console.log(
            `[fvp:engine] 🖼 FREEZE fired: capturing screenshot for snip ${winner.id}`,
          );
          try {
            const src = await playback.screenshot();
            if (ownership.current.freezeSnipId === targetId) {
              useAppStore.setState({ freezeFrameSrc: src });
              console.log(`[fvp:engine] 🖼 FREEZE active: still image displayed`);
            }
          } catch (err) {
            console.warn(`[fvp:engine] 🖼 FREEZE screenshot failed:`, err);
            ownership.current.freezeFailedId = targetId;
            if (ownership.current.freezeSnipId === targetId) {
              ownership.current.freezeSnipId = null;
            }
          }
        }
        // A Silence snip overlapping the freeze still mutes: the freeze
        // only wins the PICTURE.
        const silenceToo = containing.some((s) => s.action.type === "silence");
        if (silenceToo) {
          if (!state.muted && !ownership.current.mutedByUs) {
            try {
              await playback.setMuted(true);
              ownership.current.mutedByUs = true;
            } catch {}
          }
        } else if (ownership.current.mutedByUs) {
          try { await playback.setMuted(false); } catch {}
          ownership.current.mutedByUs = false;
        }
        schedule();
        return;
      }

      if (ownership.current.freezeSnipId) {
        const stillFreezing = activeSnips.some(
          (s) =>
            s.id === ownership.current.freezeSnipId &&
            freezeProbeMs >= s.start_ms &&
            freezeProbeMs < s.end_ms,
        );
        if (!stillFreezing) {
          useAppStore.setState({ freezeFrameSrc: null });
          ownership.current.freezeSnipId = null;
        }
      }

      // ── Silence ──
      if (winner.action.type === "silence") {
        // Stop any active beep — silence overrides beep.
        if (ownership.current.beepSnipId) {
          beepPlayer.stop();
          ownership.current.beepSnipId = null;
        }
        if (!state.muted && !ownership.current.mutedByUs) {
          console.log(
            `[fvp:engine] 🔇 SILENCE fired: muting libmpv (will unmute on snip exit)`,
          );
          try {
            await playback.setMuted(true);
            ownership.current.mutedByUs = true;
          } catch {}
        }
        schedule();
        return;
      }

      // ── Beep ──
      // Mute libmpv's audio for the snip window and overlay a sine tone via
      // Web Audio. Apply-engine enforces the 3s cap as a safety net (UI
      // already shortens long snips on action change, but a profile loaded
      // from disk might somehow contain a longer Beep snip).
      //
      // Beep only plays while ACTIVELY PLAYING. If the user is paused — or
      // selects a snip in the list (which auto-seeks the playhead into the
      // snip window) — we stay silent. Beep also stops on pause and resumes
      // on play if the playhead is still inside the snip window.
      if (winner.action.type === "beep") {
        const beepEnd = Math.min(
          winner.end_ms,
          winner.start_ms + MAX_BEEP_DURATION_MS,
        );
        const inWindow = currentMs >= winner.start_ms && currentMs < beepEnd;
        const shouldBeep = inWindow && state.playing;

        if (shouldBeep) {
          if (!state.muted && !ownership.current.mutedByUs) {
            try {
              await playback.setMuted(true);
              ownership.current.mutedByUs = true;
            } catch {}
          }
          if (ownership.current.beepSnipId !== winner.id) {
            console.log(
              `[fvp:engine] 🔔 BEEP fired: ${winner.action.freq_hz}Hz @ ${winner.action.level_db}dB for snip ${winner.id}`,
            );
            beepPlayer.start(winner.action.freq_hz, winner.action.level_db);
            ownership.current.beepSnipId = winner.id;
          } else {
            // Same snip but settings may have changed (live tuning in
            // Creator) — push updates to the running oscillator.
            beepPlayer.start(winner.action.freq_hz, winner.action.level_db);
          }
        } else {
          // Paused, past beep end, or outside the snip — release everything.
          if (ownership.current.beepSnipId) {
            beepPlayer.stop();
            ownership.current.beepSnipId = null;
          }
          if (ownership.current.mutedByUs) {
            try { await playback.setMuted(false); } catch {}
            ownership.current.mutedByUs = false;
          }
        }
        schedule();
        return;
      }

      // Winner is not a beep snip — make sure no leftover beep is running.
      if (ownership.current.beepSnipId) {
        beepPlayer.stop();
        ownership.current.beepSnipId = null;
      }

      // ── Audio-replace / Mute-dialogue / Audio-blur ──
      // All three are handled by the libmpv lavfi-complex overlay. When
      // the overlay is engaged, we keep our hands off — the filter
      // graph crossfades the effect over the snip window. When the
      // overlay is NOT engaged, fall back to Skip (for audio_replace
      // — preserves the user's "remove the audio" intent) or to
      // silence-via-mute (for mute_dialogue / audio_blur — gentler,
      // matches the user's intent of "I want to soften this part").
      if (
        winner.action.type === "audio_replace" ||
        winner.action.type === "mute_dialogue" ||
        winner.action.type === "audio_blur"
      ) {
        const a = winner.action;
        if (a.type === "audio_replace" && audioReplaceEngine.handles(winner.id)) {
          // The audio-replace engine plays the replacement clip and ducks
          // the movie (useAudioReplaceEngine) — nothing to do here.
        } else if (a.type === "audio_replace" || !state.audioOverlayActive) {
          if (a.type === "audio_replace") {
            // Skip fallback: clip not ready / unusable (see engine log).
            if (state.playing && !recentlyNavigated()) {
              if (ownership.current.lastSkipFromMs !== winner.start_ms) {
                console.log(
                  `[fvp:engine] 🔁 AUDIO-REPLACE (clip ${audioReplaceEngine.status(winner.id)} — Skip fallback) fired: ` +
                    `seek ${currentMs.toFixed(0)}ms → ${winner.end_ms}ms`,
                );
                try {
                  await playback.seek(skipChainEnd(activeSnips, winner.end_ms) / 1000);
                  ownership.current.lastSkipFromMs = winner.start_ms;
                } catch (err) {
                  console.warn("[fvp:engine] audio-replace skip fallback seek failed — retrying:", err);
                }
              }
            }
          } else {
            // Silence fallback for mute_dialogue / audio_blur — the
            // effect can't run, so mute the audio for the duration.
            if (!ownership.current.mutedByUs && !state.muted) {
              try {
                await playback.setMuted(true);
                ownership.current.mutedByUs = true;
              } catch (err) {
                console.warn("[fvp:engine] silence fallback mute failed — retrying:", err);
              }
            }
          }
        } else {
          // Overlay active — libmpv handles the effect. Make sure we
          // don't leave a stale user-mute in place.
          if (ownership.current.mutedByUs) {
            try { await playback.setMuted(false); } catch {}
            ownership.current.mutedByUs = false;
          }
        }
        schedule();
        return;
      }

      if (ownership.current.mutedByUs) {
        try { await playback.setMuted(false); } catch {}
        ownership.current.mutedByUs = false;
      }
      schedule();
    };

    wake();
    return () => {
      disposed = true;
      unsubscribe();
      cancelAnimationFrame(frame);
      watchdog?.terminate();
      if (watchdogUrl) URL.revokeObjectURL(watchdogUrl);
      void restore();
    };
  }, []);
}
