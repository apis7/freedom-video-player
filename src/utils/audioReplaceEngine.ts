import { playback } from "../ipc";
import { useAppStore } from "../state/appStore";
import type { Snip, SnipAction } from "../ipc/types";

/**
 * Audio-replace engine (design proven in tools/snip-lab).
 *
 * For each audio_replace snip:
 *   1. prepare(): cut the replacement source audio — immediately before or
 *      after the snip (+ offset), long enough to cover the snip plus a
 *      crossfade on each side — to a WAV with a SEPARATE decoder
 *      (extract_audio_clip), decode it into a WebAudio buffer.
 *   2. tick(): inside the window [start − X, end + X] play the clip from the
 *      matching offset, fade it in/out, and duck the movie inversely via
 *      mpv's `volume-gain` (the user's volume setting is never touched).
 *      Seeks / pauses / speed changes restart or retime the clip; drift
 *      over 80 ms triggers a resync (lab: typical drift 4–15 ms).
 *
 * A snip the engine can't handle (clip not ready, > 5 s, source outside
 * the file or overlapping another snip, NAS offline, non-default audio
 * device) is reported as not handled → the apply engine falls back to Skip.
 */

export const AR_MAX_SNIP_MS = 5000;
const RESYNC_MS = 80;

type ARAction = Extract<SnipAction, { type: "audio_replace" }>;

/** Source range + crossfade window for an audio_replace snip (ms). */
export function audioReplaceGeometry(a: ARAction, startMs: number, endMs: number) {
  const X = Math.max(0, a.crossfade_ms);
  const L = endMs - startMs + 2 * X;
  const off = a.offset_ms;
  const srcStartMs = a.from_before ? startMs + Math.min(0, off) - L : endMs + Math.max(0, off);
  const srcEndMs = srcStartMs + L;
  return { X, L, srcStartMs, srcEndMs, winStartMs: startMs - X, winEndMs: endMs + X };
}

/** Why an audio_replace snip can't play as a replacement (null = it can). */
export function audioReplaceProblem(snip: Snip, allSnips: Snip[], durationMs: number): string | null {
  if (snip.action.type !== "audio_replace") return null;
  const len = snip.end_ms - snip.start_ms;
  if (len <= 0) return "snip has no length";
  if (len > AR_MAX_SNIP_MS) return `longer than ${AR_MAX_SNIP_MS / 1000} s — plays as Skip`;
  const g = audioReplaceGeometry(snip.action, snip.start_ms, snip.end_ms);
  if (g.srcStartMs < 0) return "not enough audio before the snip — flip to “After snip”";
  if (durationMs > 0 && g.srcEndMs > durationMs) return "not enough audio after the snip — flip to “Before snip”";
  const hit = allSnips.find(
    (o) => o.id !== snip.id && o.start_ms < g.srcEndMs && o.end_ms > g.srcStartMs,
  );
  if (hit) return "the replacement audio would include another snip — flip direction or change the offset";
  return null;
}

/**
 * The audio-replace settings the engine will actually use. If the user's
 * settings don't fit (source would leave the file or include another snip —
 * typically a long default crossfade on a short snip reaching back into a
 * neighbouring beep/silence), try, in order: shorter crossfades, the other
 * direction, the other direction with shorter crossfades. Only if nothing
 * fits does the snip fall back to Skip.
 */
export function resolveAudioReplacePlan(
  snip: Snip,
  allSnips: Snip[],
  durationMs: number,
): { action: ARAction; note: string | null } | { action: null; problem: string } {
  if (snip.action.type !== "audio_replace") return { action: null, problem: "not audio-replace" };
  const a = snip.action;
  const asIs = audioReplaceProblem(snip, allSnips, durationMs);
  if (asIs === null) return { action: a, note: null };
  if (/longer than|no length/.test(asIs)) return { action: null, problem: asIs };
  const fades = [1000, 600, 300, 150].filter((x) => x < a.crossfade_ms);
  const tries: { action: ARAction; note: string }[] = [
    ...fades.map((x) => ({
      action: { ...a, crossfade_ms: x },
      note: `using a ${(x / 1000).toFixed(2).replace(/0$/, "")} s crossfade (${(a.crossfade_ms / 1000).toFixed(1)} s ${asIs.includes("another snip") ? "would include another snip" : "doesn't fit"})`,
    })),
    {
      action: { ...a, from_before: !a.from_before, offset_ms: 0 },
      note: `using audio from ${a.from_before ? "after" : "before"} the snip (${a.from_before ? "before" : "after"}: ${asIs})`,
    },
    ...[a.crossfade_ms, ...fades].slice(1).map((x) => ({
      action: { ...a, from_before: !a.from_before, offset_ms: 0, crossfade_ms: x },
      note: `using audio from ${a.from_before ? "after" : "before"} the snip with a ${(x / 1000).toFixed(2).replace(/0$/, "")} s crossfade`,
    })),
  ];
  for (const t of tries) {
    if (audioReplaceProblem({ ...snip, action: t.action }, allSnips, durationMs) === null) return t;
  }
  return { action: null, problem: asIs };
}

interface Clip {
  key: string;
  buf: AudioBuffer | null;
  /** Settings actually used (may be auto-adjusted from the snip's). */
  action?: ARAction;
  error?: string;
}
interface Active {
  snipId: string;
  winEndS: number;
  node: AudioBufferSourceNode;
  gain: GainNode;
  startedCtx: number;
  startedClip: number;
  rate: number;
  graceUntil: number;
}

export interface TickInput {
  snips: Snip[]; // active audio_replace snips (A/B already applied)
  posS: number;
  playing: boolean;
  speed: number;
  volume: number; // 0–150, mpv scale
  muted: boolean;
  /** A higher-priority snip (skip/freeze/silence/beep) covers the playhead. */
  suppressed: boolean;
}

const log = (msg: string) => {
  void playback.audioReplaceLog(msg).catch(() => {});
};

class AudioReplaceEngine {
  private ctx: AudioContext | null = null;
  private clips = new Map<string, Clip>();
  private active: Active | null = null;
  private exitedAtEnd: { snipId: string; winEndS: number } | null = null;
  private gainDb = 0;
  private gainAt = 0;
  private path: string | null = null;
  private lastPos = { pos: -1, at: 0 };
  private deviceWarned = false;
  private prepareGen = 0;

  private audio(): AudioContext {
    if (!this.ctx) this.ctx = new AudioContext();
    if (this.ctx.state === "suspended") void this.ctx.resume();
    return this.ctx;
  }

  /** Non-default mpv output device → WebAudio would play elsewhere. */
  private deviceOk(): boolean {
    const devs = useAppStore.getState().audioDevices;
    const sel = devs.find((d) => d.selected);
    const ok = !sel || sel.name === "auto";
    if (!ok && !this.deviceWarned) {
      this.deviceWarned = true;
      log(`non-default audio device "${sel!.description}" selected — audio-replace snips fall back to Skip`);
      useAppStore
        .getState()
        .showToast(
          `Audio-replace snips play as Skip while a specific audio device (${sel!.description}) is selected. Choose the default device to hear replacements.`,
          "info",
          8000,
        );
    }
    return ok;
  }

  /** True when the engine will play this snip (so don't Skip it). */
  handles(snipId: string): boolean {
    return !!this.clips.get(snipId)?.buf && this.deviceOk();
  }

  status(snipId: string): "ready" | "preparing" | "error" | "none" {
    const c = this.clips.get(snipId);
    if (!c) return "none";
    if (c.error) return "error";
    return c.buf ? "ready" : "preparing";
  }

  async prepare(arSnips: Snip[], allSnips: Snip[], path: string, durationS: number): Promise<void> {
    const gen = ++this.prepareGen;
    if (path !== this.path) {
      this.reset();
      this.path = path;
    }
    const durMs = durationS * 1000;
    const keep = new Set(arSnips.map((s) => s.id));
    for (const id of [...this.clips.keys()]) if (!keep.has(id)) this.clips.delete(id);
    for (const s of arSnips) {
      if (s.action.type !== "audio_replace") continue;
      const plan = resolveAudioReplacePlan(s, allSnips, durMs);
      const neighbours = allSnips
        .filter((o) => o.id !== s.id && Math.abs(o.start_ms - s.start_ms) < 30_000)
        .map((o) => [o.start_ms, o.end_ms]);
      const key = JSON.stringify([path, s.start_ms, s.end_ms, s.action, neighbours]);
      if (this.clips.get(s.id)?.key === key) continue;
      const clip: Clip = { key, buf: null };
      this.clips.set(s.id, clip);
      if (!plan.action) {
        clip.error = (plan as { problem: string }).problem;
        log(`snip ${s.start_ms}-${s.end_ms}ms: ${clip.error} — nothing fits, plays as Skip`);
        continue;
      }
      clip.action = plan.action;
      if ("note" in plan && plan.note) log(`snip ${s.start_ms}-${s.end_ms}ms: ${plan.note}`);
      const g = audioReplaceGeometry(plan.action, s.start_ms, s.end_ms);
      const t0 = performance.now();
      try {
        const wav = await playback.extractAudioClip(path, g.srcStartMs / 1000, g.srcEndMs / 1000);
        const kb = wav.byteLength / 1024;
        const buf = await this.audio().decodeAudioData(wav);
        if (gen !== this.prepareGen && this.clips.get(s.id)?.key !== key) continue;
        if (this.clips.get(s.id)?.key !== key) continue;
        clip.buf = buf;
        log(
          `clip ready for snip ${s.start_ms}-${s.end_ms}ms (${plan.action.from_before ? "before" : "after"}, xfade ${plan.action.crossfade_ms}ms): ` +
            `source ${(g.srcStartMs / 1000).toFixed(2)}-${(g.srcEndMs / 1000).toFixed(2)} s, ` +
            `${buf.duration.toFixed(2)} s, ${kb.toFixed(0)} KB, ${(performance.now() - t0).toFixed(0)} ms`,
        );
      } catch (e) {
        clip.error = String(e);
        log(`clip for snip ${s.start_ms}-${s.end_ms}ms failed (→ Skip): ${e}`);
      }
    }
  }

  private stop(why: string) {
    if (!this.active) return;
    try {
      this.active.node.stop();
    } catch {}
    this.active.node.disconnect();
    this.active.gain.disconnect();
    log(`clip stopped (${why})`);
    this.active = null;
  }

  private setDuck(factor: number, force = false) {
    const db = factor >= 0.999 ? 0 : Math.max(-96, 20 * Math.log10(Math.max(factor, 1e-5)));
    const now = performance.now();
    if (!force && Math.abs(db - this.gainDb) < 0.5) return;
    if (!force && now - this.gainAt < 30) return;
    this.gainDb = db;
    this.gainAt = now;
    void playback.setVolumeGain(db).catch(() => {});
  }

  tick(t: TickInput): void {
    // Interpolate between mpv position events (they arrive per frame).
    const now = performance.now();
    if (t.posS !== this.lastPos.pos) this.lastPos = { pos: t.posS, at: now };
    const pos = t.playing ? t.posS + Math.min(0.1, ((now - this.lastPos.at) / 1000) * t.speed) : t.posS;

    let hit: { s: Snip; g: ReturnType<typeof audioReplaceGeometry>; buf: AudioBuffer } | null = null;
    if (!t.suppressed && this.deviceOk()) {
      for (const s of t.snips) {
        if (s.action.type !== "audio_replace") continue;
        const clip = this.clips.get(s.id);
        // Geometry from the settings actually used (may be auto-adjusted).
        const g = audioReplaceGeometry(clip?.action ?? s.action, s.start_ms, s.end_ms);
        if (pos * 1000 < g.winStartMs || pos * 1000 >= g.winEndMs) continue;
        if (this.exitedAtEnd?.snipId === s.id && pos > this.exitedAtEnd.winEndS - 0.25) continue;
        const buf = clip?.buf;
        if (!buf) continue;
        hit = { s, g, buf };
        break;
      }
    }
    if (this.exitedAtEnd && (pos < this.exitedAtEnd.winEndS - 0.25 || pos > this.exitedAtEnd.winEndS + 1)) {
      this.exitedAtEnd = null;
    }

    if (!hit || !t.playing) {
      if (this.active && t.playing && pos >= this.active.winEndS - 0.05) {
        this.exitedAtEnd = { snipId: this.active.snipId, winEndS: this.active.winEndS };
      }
      if (this.active) this.stop(!t.playing ? "paused" : t.suppressed ? "overridden" : "left window");
      if (this.gainDb !== 0) this.setDuck(1, true);
      return;
    }

    const { s, g, buf } = hit;
    const X = g.X / 1000;
    const startS = s.start_ms / 1000;
    const endS = s.end_ms / 1000;
    const winStartS = g.winStartMs / 1000;
    const clipT = pos - winStartS;
    const fade = X === 0 ? 1 : pos < startS ? (pos - winStartS) / X : pos > endS ? (g.winEndMs / 1000 - pos) / X : 1;
    const f = Math.max(0, Math.min(1, fade));
    // mpv's volume curve is cubic — match it so the clip sits at the same loudness.
    const userLin = t.muted ? 0 : Math.pow(Math.max(0, t.volume) / 100, 3);
    const ctx = this.audio();

    if (this.active && this.active.snipId === s.id) {
      const actual = (ctx.currentTime - this.active.startedCtx) * this.active.rate + this.active.startedClip;
      const drift = (actual - clipT) * 1000;
      if ((performance.now() > this.active.graceUntil && Math.abs(drift) > RESYNC_MS) || this.active.rate !== t.speed) {
        this.stop(`resync (drift ${drift.toFixed(0)} ms, speed ${t.speed})`);
      }
    } else if (this.active) {
      this.stop("different snip");
    }

    if (!this.active) {
      const node = ctx.createBufferSource();
      node.buffer = buf;
      node.playbackRate.value = t.speed;
      const gain = ctx.createGain();
      gain.gain.value = f * userLin;
      node.connect(gain).connect(ctx.destination);
      const at = Math.max(0, Math.min(buf.duration - 0.01, clipT));
      node.start(0, at);
      this.active = {
        snipId: s.id,
        winEndS: g.winEndMs / 1000,
        node,
        gain,
        startedCtx: ctx.currentTime,
        startedClip: at,
        rate: t.speed,
        graceUntil: performance.now() + 150,
      };
      log(`clip playing from +${at.toFixed(2)} s (snip ${s.start_ms}-${s.end_ms}ms)`);
    }
    this.active.gain.gain.setTargetAtTime(f * userLin, ctx.currentTime, 0.015);
    this.setDuck(1 - f);
  }

  /** Stop playback and drop all clips (file change / unmount). */
  reset(): void {
    this.stop("reset");
    this.clips.clear();
    this.exitedAtEnd = null;
    this.path = null;
    if (this.gainDb !== 0) this.setDuck(1, true);
    this.deviceWarned = false;
  }
}

export const audioReplaceEngine = new AudioReplaceEngine();
