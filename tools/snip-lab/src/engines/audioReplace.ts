import type { Ctx, LabSnip, Playback, SnipEngine } from "./types";

/**
 * Audio-replace, NEW design (candidate for FVP):
 *
 *   1. prepare(): for each snip, work out the replacement source range
 *      (before/after the snip + offset, long enough to cover the snip plus
 *      a crossfade on each side) and pre-render it to a WAV with a separate
 *      decoder (lab_extract_audio). Both directions work; no mpv filter
 *      graph, no file reloads.
 *   2. tick(): inside the window [start − X, end + X] play that clip via
 *      WebAudio from the matching offset, ramp the clip in/out and duck
 *      mpv's volume inversely. Seeks / pauses / speed changes just restart
 *      or retime the clip. Drift between where the clip SHOULD be and
 *      where it IS gets measured and logged — that's the key number this
 *      experiment exists to find out.
 */

interface Clip {
  key: string;
  srcStart: number;
  srcEnd: number;
  buf: AudioBuffer | null;
  error?: string;
}

interface Active {
  snipId: string;
  winEnd: number;
  node: AudioBufferSourceNode;
  gain: GainNode;
  startedCtx: number;
  startedClip: number;
  rate: number;
  graceUntil: number; // ignore drift right after (re)start
}

const clips = new Map<string, Clip>();
let active: Active | null = null;
/** Snip whose window we just left at its END — don't re-enter it on the
 *  slightly-stale position of the next mpv event (caused a 15 ms blip). */
let exitedAtEnd: { snipId: string; winEnd: number } | null = null;
/** Diagnostics: snips already reported as "in window but not ready". */
const reportedNotReady = new Set<string>();
let lastDuck = -1;
let lastDuckAt = 0;
const drift = { n: 0, sum: 0, max: 0, resyncs: 0 };

// ── Measurements for the self-test ──
const samples: number[] = []; // |drift| ms
let starts = 0;
let duckMin = Infinity;
let duckMax = -Infinity;
export function audioReplaceStats() {
  const sorted = [...samples].sort((a, b) => a - b);
  const pct = (q: number) => (sorted.length ? sorted[Math.min(sorted.length - 1, Math.floor(q * sorted.length))]! : 0);
  return {
    driftSamples: samples.length,
    driftAvgMs: samples.length ? samples.reduce((a, b) => a + b, 0) / samples.length : 0,
    driftP95Ms: pct(0.95),
    driftMaxMs: sorted.length ? sorted[sorted.length - 1]! : 0,
    resyncs: drift.resyncs,
    clipStarts: starts,
    movieVolumeMin: isFinite(duckMin) ? duckMin : null,
    movieVolumeMax: isFinite(duckMax) ? duckMax : null,
  };
}
export function resetAudioReplaceStats() {
  samples.length = 0;
  starts = 0;
  drift.n = drift.sum = drift.max = drift.resyncs = 0;
  duckMin = Infinity;
  duckMax = -Infinity;
}
/** "ready" | "pending" | "error: …" for a snip's prepared clip. */
export function clipStatus(snipId: string): string {
  const c = clips.get(snipId);
  if (!c) return "pending";
  if (c.error) return `error: ${c.error}`;
  return c.buf ? "ready" : "pending";
}

const num = (v: unknown, d: number) => (typeof v === "number" && isFinite(v) ? v : d);

function geometry(s: LabSnip) {
  const X = Math.max(0, num(s.params.crossfade_ms, 400)) / 1000;
  const off = num(s.params.offset_s, 0);
  const D = s.endS - s.startS;
  const L = D + 2 * X;
  let srcStart: number, srcEnd: number;
  if (s.params.direction === "after") {
    srcStart = s.endS + Math.max(0, off);
    srcEnd = srcStart + L;
  } else {
    srcEnd = s.startS + Math.min(0, off);
    srcStart = srcEnd - L;
  }
  return { X, D, L, srcStart, srcEnd, winStart: s.startS - X, winEnd: s.endS + X };
}

const keyOf = (s: LabSnip, path: string) =>
  JSON.stringify([path, s.startS, s.endS, s.params.direction, s.params.offset_s, s.params.crossfade_ms]);

function stopActive(ctx: Ctx, why: string) {
  if (!active) return;
  try {
    active.node.stop();
  } catch {}
  active.node.disconnect();
  active.gain.disconnect();
  ctx.log(`clip stopped (${why})`);
  active = null;
}

function duck(ctx: Ctx, pb: Playback, g: number, force = false) {
  const target = pb.userVolume * (1 - g);
  const now = performance.now();
  if (!force && Math.abs(target - lastDuck) < 0.5) return;
  if (!force && now - lastDuckAt < 30) return; // ~33 volume steps/s max
  lastDuck = target;
  lastDuckAt = now;
  duckMin = Math.min(duckMin, target);
  duckMax = Math.max(duckMax, target);
  void ctx.setVolume(target);
}

export const audioReplaceEngine: SnipEngine = {
  type: "audio_replace",
  label: "Audio replace (new design)",
  description:
    "Plays pre-rendered nearby audio over the snip with a crossfade while ducking the movie's volume. " +
    "Watch the drift stats: that's how far the clip is from where it should be.",
  fields: [
    { key: "direction", label: "Source", kind: "select", options: ["before", "after"], default: "before" },
    { key: "offset_s", label: "Offset (s)", kind: "number", min: -30, max: 30, step: 0.1, default: 0,
      help: "Slide the source away from the snip (before: ≤ 0, after: ≥ 0)" },
    { key: "crossfade_ms", label: "Crossfade (ms)", kind: "number", min: 0, max: 3000, step: 50, default: 400 },
  ],

  async prepare(snips, pb, ctx) {
    if (!pb.path) return;
    for (const s of snips) {
      const key = keyOf(s, pb.path);
      if (clips.get(s.id)?.key === key) continue;
      const g = geometry(s);
      const clip: Clip = { key, srcStart: g.srcStart, srcEnd: g.srcEnd, buf: null };
      clips.set(s.id, clip);
      if (g.D <= 0) {
        clip.error = "snip has no length";
      } else if (g.srcStart < 0 || (pb.durS > 0 && g.srcEnd > pb.durS)) {
        clip.error = `source ${g.srcStart.toFixed(2)}–${g.srcEnd.toFixed(2)} s is outside the file — flip direction`;
      } else {
        const hit = snips.find(
          (o) => o.id !== s.id && o.startS < g.srcEnd && o.endS > g.srcStart,
        );
        if (hit) {
          clip.error = `source ${g.srcStart.toFixed(2)}–${g.srcEnd.toFixed(2)} s overlaps another snip (${hit.startS.toFixed(2)}–${hit.endS.toFixed(2)})`;
        }
      }
      if (clip.error) {
        ctx.log(`snip ${s.startS.toFixed(2)}: ${clip.error}`, "warn");
        continue;
      }
      if (g.D > 5) ctx.log(`snip ${s.startS.toFixed(2)} is ${g.D.toFixed(1)} s (FVP caps audio-replace at 5 s)`, "warn");
      const t0 = performance.now();
      try {
        const wav = await ctx.extractAudio(pb.path, g.srcStart, g.srcEnd);
        const kb = wav.byteLength / 1024; // decodeAudioData detaches `wav`
        const buf = await ctx.audio.decodeAudioData(wav);
        if (clips.get(s.id)?.key !== key) continue; // edited meanwhile
        clip.buf = buf;
        ctx.log(
          `prepared clip for snip ${s.startS.toFixed(2)}–${s.endS.toFixed(2)}: source ${g.srcStart.toFixed(2)}–${g.srcEnd.toFixed(2)} s ` +
            `(${buf.duration.toFixed(2)} s, ${kb.toFixed(0)} KB) in ${(performance.now() - t0).toFixed(0)} ms`,
        );
      } catch (e) {
        clip.error = String(e);
        ctx.log(`extract failed: ${e}`, "error");
      }
    }
  },

  tick(snips, pb, ctx) {
    // Which snip window are we in?
    let inWin: { s: LabSnip; g: ReturnType<typeof geometry>; clip: Clip } | null = null;
    for (const s of snips) {
      const g = geometry(s);
      if (pb.posS < g.winStart || pb.posS >= g.winEnd) continue;
      if (exitedAtEnd?.snipId === s.id && pb.posS > exitedAtEnd.winEnd - 0.25) continue;
      const clip = clips.get(s.id);
      if (!clip?.buf) {
        if (!reportedNotReady.has(s.id)) {
          reportedNotReady.add(s.id);
          ctx.log(
            `in snip window at ${pb.posS.toFixed(2)} s but clip not ready (${clip ? (clip.error ?? "still preparing") : "never prepared"}) — skipping this pass`,
            "warn",
          );
        }
        continue;
      }
      inWin = { s, g, clip };
      break;
    }
    if (exitedAtEnd && (pb.posS < exitedAtEnd.winEnd - 0.25 || pb.posS > exitedAtEnd.winEnd + 1)) exitedAtEnd = null;

    if (!inWin || pb.paused) {
      if (active && !pb.paused && pb.posS >= active.winEnd - 0.05) {
        exitedAtEnd = { snipId: active.snipId, winEnd: active.winEnd };
      }
      if (active) stopActive(ctx, pb.paused ? "paused" : "left window");
      if (lastDuck !== pb.userVolume) duck(ctx, pb, 0, true);
      ctx.stat("state", pb.paused ? "paused" : "idle");
      return;
    }

    const { s, g, clip } = inWin;
    const clipT = pb.posS - g.winStart; // where the clip SHOULD be
    const fade =
      g.X === 0
        ? 1
        : pb.posS < s.startS
          ? (pb.posS - g.winStart) / g.X
          : pb.posS > s.endS
            ? (g.winEnd - pb.posS) / g.X
            : 1;
    const gVal = Math.max(0, Math.min(1, fade));

    const now = ctx.audio.currentTime;
    if (active && active.snipId === s.id) {
      const actual = (now - active.startedCtx) * active.rate + active.startedClip;
      const d = (actual - clipT) * 1000;
      if (performance.now() > active.graceUntil) {
        drift.n++;
        drift.sum += Math.abs(d);
        drift.max = Math.max(drift.max, Math.abs(d));
        samples.push(Math.abs(d));
        ctx.stat("drift now", `${d.toFixed(0)} ms`);
        ctx.stat("drift avg / max", `${(drift.sum / drift.n).toFixed(0)} / ${drift.max.toFixed(0)} ms`);
      }
      if (Math.abs(d) > 80 || active.rate !== pb.speed) {
        drift.resyncs++;
        ctx.stat("resyncs", String(drift.resyncs));
        stopActive(ctx, `resync (drift ${d.toFixed(0)} ms, speed ${pb.speed})`);
      }
    } else if (active) {
      stopActive(ctx, "different snip");
    }

    if (!active) {
      const node = ctx.audio.createBufferSource();
      node.buffer = clip.buf;
      node.playbackRate.value = pb.speed;
      const gain = ctx.audio.createGain();
      gain.gain.value = gVal;
      node.connect(gain).connect(ctx.out);
      const startAt = Math.max(0, Math.min(clip.buf!.duration - 0.01, clipT));
      node.start(0, startAt);
      starts++;
      active = {
        snipId: s.id,
        winEnd: g.winEnd,
        node,
        gain,
        startedCtx: ctx.audio.currentTime,
        startedClip: startAt,
        rate: pb.speed,
        graceUntil: performance.now() + 150,
      };
      ctx.log(`clip started at +${startAt.toFixed(2)} s (snip ${s.startS.toFixed(2)}–${s.endS.toFixed(2)}, ${s.params.direction})`);
    }

    active.gain.gain.setTargetAtTime(gVal, ctx.audio.currentTime, 0.015);
    duck(ctx, pb, gVal);
    ctx.stat("state", `replacing (clip ${(gVal * 100).toFixed(0)}%, movie ${((1 - gVal) * 100).toFixed(0)}%)`);
  },

  reset(ctx) {
    if (active) stopActive(ctx, "reset");
    clips.clear();
    reportedNotReady.clear();
    exitedAtEnd = null;
    drift.n = drift.sum = drift.max = drift.resyncs = 0;
    lastDuck = -1;
  },
};
