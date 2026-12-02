import { playback } from "../ipc";
import { useAppStore } from "../state/appStore";
import { SKIP_XFADE_AUDIO_MS } from "../ipc/types";
import type { Snip } from "../ipc/types";

/**
 * Skip "XFade audio" engine.
 *
 * A skip snip with `xfade_audio: true` still jumps the picture instantly,
 * but instead of a hard audio cut:
 *   - the audio of the first X ms of the skipped span ([start, start+X]),
 *     pre-cut to a WAV with a separate decoder (extract_audio_clip) and
 *     decoded into a WebAudio buffer, plays from the moment of the jump and
 *     fades OUT on an equal-power cos curve;
 *   - the movie's own audio after the jump fades IN on a sin curve via mpv's
 *     `volume-gain` (the user's volume setting is never touched).
 * X = SKIP_XFADE_AUDIO_MS (1.25 s), shortened when the skip itself or the
 * content after it (up to the next skip / end of file) is shorter, and
 * dropped below 50 ms. Same geometry as the GeniusTV gateway bake
 * (services/gateway/bake/graph.py skip_xfades).
 *
 * The video jump is never delayed: if the clip isn't ready (still
 * extracting, failed, non-default audio device) the skip is a plain skip.
 */

const MIN_X_MS = 50;
/** Only crossfade when the skip is entered by playing into it (not when
 *  the user seeks into the middle of a skipped span). */
const ENTRY_TOLERANCE_MS = 400;
const RAMP_STEP_MS = 25;

export interface SkipXfadeSpan {
  /** Merged skipped span (overlapping/touching skips joined). */
  startMs: number;
  endMs: number;
  /** Crossfade length actually used. */
  xMs: number;
}

/** Skip spans that should crossfade, with their (possibly shortened) X. */
export function skipXfadeSpans(snips: Snip[], durationMs: number): SkipXfadeSpan[] {
  const skips = snips
    .filter((s) => s.action.type === "skip" && s.end_ms > s.start_ms)
    .sort((a, b) => a.start_ms - b.start_ms);
  const merged: { a: number; b: number; xf: boolean }[] = [];
  for (const s of skips) {
    const xf = s.action.type === "skip" && s.action.xfade_audio === true;
    const last = merged[merged.length - 1];
    if (last && s.start_ms <= last.b) {
      last.b = Math.max(last.b, s.end_ms);
      last.xf = last.xf || xf;
    } else {
      merged.push({ a: s.start_ms, b: s.end_ms, xf });
    }
  }
  const out: SkipXfadeSpan[] = [];
  merged.forEach((m, i) => {
    if (!m.xf) return;
    const nextStart = i + 1 < merged.length ? merged[i + 1].a : durationMs;
    const after = nextStart - m.b;
    if (after <= 0) return; // skip runs to the end of the movie
    const x = Math.min(SKIP_XFADE_AUDIO_MS, m.b - m.a, after);
    if (x >= MIN_X_MS) out.push({ startMs: m.a, endMs: m.b, xMs: x });
  });
  return out;
}

interface Clip {
  key: string;
  buf: AudioBuffer | null;
  error?: string;
}

const log = (msg: string) => {
  void playback.audioReplaceLog(`[skip-xfade] ${msg}`).catch(() => {});
};

class SkipXfadeEngine {
  private ctx: AudioContext | null = null;
  private path: string | null = null;
  private spans: SkipXfadeSpan[] = [];
  private clips = new Map<string, Clip>();
  private node: AudioBufferSourceNode | null = null;
  private gain: GainNode | null = null;
  private rampTimer: number | null = null;
  private gainTouched = false;

  private audio(): AudioContext {
    if (!this.ctx) this.ctx = new AudioContext();
    if (this.ctx.state === "suspended") void this.ctx.resume();
    return this.ctx;
  }

  private static keyOf(path: string, s: SkipXfadeSpan) {
    return `${path}|${s.startMs}|${s.xMs}`;
  }

  /** Pre-cut the [start, start+X] audio for every xfade skip. */
  async prepare(snips: Snip[], path: string, durationS: number): Promise<void> {
    if (path !== this.path) {
      this.reset();
      this.path = path;
    }
    this.spans = skipXfadeSpans(snips, durationS * 1000);
    const keep = new Set(this.spans.map((s) => SkipXfadeEngine.keyOf(path, s)));
    for (const k of [...this.clips.keys()]) if (!keep.has(k)) this.clips.delete(k);
    for (const s of this.spans) {
      const key = SkipXfadeEngine.keyOf(path, s);
      if (this.clips.has(key)) continue;
      const clip: Clip = { key, buf: null };
      this.clips.set(key, clip);
      try {
        const wav = await playback.extractAudioClip(path, s.startMs / 1000, (s.startMs + s.xMs) / 1000);
        const buf = await this.audio().decodeAudioData(wav);
        if (this.clips.get(key) !== clip) continue; // superseded meanwhile
        clip.buf = buf;
        log(`clip ready for skip ${s.startMs}-${s.endMs}ms (x ${s.xMs}ms, ${buf.duration.toFixed(2)} s)`);
      } catch (e) {
        clip.error = String(e);
        log(`clip for skip ${s.startMs}-${s.endMs}ms failed (plain skip): ${e}`);
      }
    }
  }

  /** Non-default mpv output device → WebAudio would play elsewhere. */
  private deviceOk(): boolean {
    const sel = useAppStore.getState().audioDevices.find((d) => d.selected);
    return !sel || sel.name === "auto";
  }

  /**
   * Called by the apply engine right as a skip fires, BEFORE the seek is
   * awaited. Starts the crossfade if this skip is an xfade skip entered by
   * playing into it and its clip is ready. Never blocks; returns whether a
   * crossfade started (false → plain skip).
   */
  fire(currentMs: number): boolean {
    if (!this.path) return false;
    const span = this.spans.find((s) => currentMs >= s.startMs - ENTRY_TOLERANCE_MS && currentMs < s.endMs);
    if (!span) return false;
    if (currentMs - span.startMs > ENTRY_TOLERANCE_MS) return false; // seeked into the middle
    const clip = this.clips.get(SkipXfadeEngine.keyOf(this.path, span));
    if (!clip?.buf) {
      log(`skip ${span.startMs}-${span.endMs}ms: clip ${clip?.error ? "failed" : "not ready"} — plain skip`);
      return false;
    }
    if (!this.deviceOk()) return false;

    this.cancel();
    const st = useAppStore.getState();
    const speed = st.playbackSpeed > 0 ? st.playbackSpeed : 1;
    // mpv's volume curve is cubic — match it so the tail sits at the same loudness.
    const userLin = st.muted ? 0 : Math.pow(Math.max(0, st.volume) / 100, 3);
    const durS = span.xMs / 1000 / speed;

    // Outgoing tail: cos fade-out.
    const ctx = this.audio();
    const node = ctx.createBufferSource();
    node.buffer = clip.buf;
    node.playbackRate.value = speed;
    const gain = ctx.createGain();
    const N = 64;
    const curve = new Float32Array(N);
    for (let i = 0; i < N; i++) curve[i] = Math.cos(((i / (N - 1)) * Math.PI) / 2) * userLin;
    gain.gain.value = curve[0];
    gain.gain.setValueCurveAtTime(curve, ctx.currentTime, durS);
    node.connect(gain).connect(ctx.destination);
    node.start(0, 0, clip.buf.duration);
    node.onended = () => {
      if (this.node === node) this.stopTail();
    };
    this.node = node;
    this.gain = gain;

    // Incoming movie audio: sin fade-in via volume-gain.
    const t0 = performance.now();
    const step = () => {
      const s = useAppStore.getState();
      const posMs = s.position * 1000;
      // Paused, file changed, or user jumped away → stop, restore volume.
      if (!s.playing || s.currentFile !== this.path || posMs < span.startMs - 500 || posMs > span.endMs + span.xMs + 1500) {
        this.cancel();
        return;
      }
      const u = ((performance.now() - t0) / 1000) * speed / (span.xMs / 1000);
      if (u >= 1) {
        this.setGain(0);
        this.gainTouched = false;
        if (this.rampTimer !== null) window.clearInterval(this.rampTimer);
        this.rampTimer = null;
        return;
      }
      const lin = Math.sin((Math.max(0, u) * Math.PI) / 2);
      this.setGain(Math.max(-96, 20 * Math.log10(Math.max(lin, 1e-5))));
    };
    this.setGain(-96);
    this.gainTouched = true;
    this.rampTimer = window.setInterval(step, RAMP_STEP_MS);
    log(`crossfade started for skip ${span.startMs}-${span.endMs}ms (x ${span.xMs}ms, speed ${speed})`);
    return true;
  }

  private setGain(db: number) {
    void playback.setVolumeGain(db).catch(() => {});
  }

  private stopTail() {
    if (!this.node) return;
    try {
      this.node.stop();
    } catch {}
    this.node.disconnect();
    this.gain?.disconnect();
    this.node = null;
    this.gain = null;
  }

  /** Stop any running crossfade and restore full movie volume. */
  cancel(): void {
    this.stopTail();
    if (this.rampTimer !== null) {
      window.clearInterval(this.rampTimer);
      this.rampTimer = null;
    }
    if (this.gainTouched) {
      this.setGain(0);
      this.gainTouched = false;
    }
  }

  /** Drop all clips (file change / unmount). */
  reset(): void {
    this.cancel();
    this.clips.clear();
    this.spans = [];
    this.path = null;
  }
}

export const skipXfadeEngine = new SkipXfadeEngine();
