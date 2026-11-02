import { invoke } from "@tauri-apps/api/core";
import { audioReplaceStats, clipStatus, resetAudioReplaceStats } from "./engines/audioReplace";
import type { Ctx, LabSnip, Playback } from "./engines/types";

/**
 * Unattended self-test for the audio-replace engine.
 *
 *   snip-lab.exe --selftest "<video>" --at 600 --len 3 --out report.json [--audible]
 *
 * Runs a fixed set of scenarios against one test snip, collects the
 * engine's measurements per scenario (drift vs. where the clip should be,
 * resyncs, clip starts, movie-volume ducking range), writes a JSON report
 * and exits. Muted unless --audible (mpv muted + lab master gain 0) — the
 * engine still runs exactly the same, the speakers just stay quiet.
 */
export interface SelfTestArgs {
  file: string;
  at: number;
  len: number;
  out: string;
  audible: boolean;
}

export interface SelfTestApi {
  args: SelfTestArgs;
  ctx: Ctx;
  getPb: () => Playback;
  setSnips: (s: LabSnip[]) => void;
  getLogs: () => string[];
  master: GainNode;
}

const sleep = (ms: number) => new Promise((r) => setTimeout(r, ms));

export async function runSelfTest(api: SelfTestApi): Promise<void> {
  const { args, ctx, getPb } = api;
  const X = 0.4;
  const { at, len } = args;
  const report: Record<string, unknown> & { scenarios: unknown[]; errors: string[] } = {
    started: new Date().toISOString(),
    file: args.file,
    snip: { at, len, crossfadeS: X },
    audible: args.audible,
    scenarios: [],
    errors: [],
  };

  const waitFor = async (cond: () => boolean, ms: number, what: string) => {
    const t0 = performance.now();
    while (!cond()) {
      if (performance.now() - t0 > ms) throw new Error(`timeout waiting for ${what}`);
      await sleep(50);
    }
  };
  const seek = async (s: number) => {
    await invoke("lab_seek", { seconds: Math.max(0, s) });
    await waitFor(() => Math.abs(getPb().posS - Math.max(0, s)) < 0.6, 8000, `seek to ${s.toFixed(2)}`);
  };
  const pause = async (p: boolean) => {
    await invoke("lab_set_pause", { paused: p });
    // Same path the UI uses to stay in step with mpv's real state.
    await (window as unknown as { __labSync?: () => Promise<void> }).__labSync?.();
  };
  const playUntil = async (pos: number, ms: number) => {
    await pause(false);
    // Checkpoints: what the engine sees (position, paused flag, clip status).
    const probe = window.setInterval(() => {
      const p = getPb();
      ctx.log(`  · pos ${p.posS.toFixed(2)} paused=${p.paused} speed=${p.speed} clip=${clipStatus("selftest")}`);
    }, 700);
    try {
      await waitFor(() => getPb().posS >= pos, ms, `playhead to reach ${pos.toFixed(2)}`);
    } finally {
      window.clearInterval(probe);
    }
  };
  const scenario = async (name: string, fn: () => Promise<void>) => {
    ctx.log(`── self-test scenario: ${name} (clip=${clipStatus("selftest")}, pos ${getPb().posS.toFixed(2)})`);
    resetAudioReplaceStats();
    const t0 = performance.now();
    let error: string | null = null;
    try {
      await fn();
    } catch (e) {
      error = String(e);
      ctx.log(`scenario "${name}" failed: ${error}`, "error");
    }
    await pause(true);
    await sleep(300);
    report.scenarios.push({ name, durationMs: Math.round(performance.now() - t0), error, ...audioReplaceStats() });
  };
  const waitClip = async () => {
    await waitFor(() => clipStatus("selftest") !== "pending", 45_000, "replacement clip to be prepared");
    const st = clipStatus("selftest");
    if (st.startsWith("error")) throw new Error(st);
  };

  try {
    if (!args.audible) {
      api.master.gain.value = 0;
      await invoke("lab_set_mute", { muted: true });
    }
    await api.ctx.audio.resume();
    report.audioContextState = api.ctx.audio.state;
    report.audioOutputLatencyMs = Math.round(((api.ctx.audio as AudioContext & { outputLatency?: number }).outputLatency ?? 0) * 1000);

    const tOpen = performance.now();
    await invoke("lab_open", { path: args.file });
    await waitFor(() => getPb().durS > 0 && !!getPb().path, 30_000, "file to load");
    await sleep(600); // let the lab's own per-file snip restore run first
    report.openMs = Math.round(performance.now() - tOpen);
    report.durationS = getPb().durS;

    const snip: LabSnip = {
      id: "selftest",
      type: "audio_replace",
      startS: at,
      endS: at + len,
      params: { direction: "before", offset_s: 0, crossfade_ms: X * 1000 },
    };
    const tPrep = performance.now();
    api.setSnips([snip]);
    await sleep(500);
    await waitClip();
    report.prepareBeforeMs = Math.round(performance.now() - tPrep);

    await scenario("play through (from 3 s before)", async () => {
      await seek(at - 3);
      await playUntil(at + len + X + 0.5, (len + 10) * 1000);
    });
    await scenario("seek into the middle of the snip", async () => {
      await seek(at + len / 2);
      await playUntil(at + len + X + 0.3, 15_000);
    });
    await scenario("pause 1.2 s inside the snip, then resume", async () => {
      await seek(at - 1);
      await playUntil(at + Math.min(1, len / 2), 15_000);
      await pause(true);
      await sleep(1200);
      await playUntil(at + len + X + 0.3, 15_000);
    });
    await scenario("1.5x speed", async () => {
      await invoke("lab_set_speed", { speed: 1.5 });
      await sleep(200);
      await seek(at - 2);
      await playUntil(at + len + X + 0.3, 15_000);
      await invoke("lab_set_speed", { speed: 1 });
      await sleep(200);
    });

    const tPrep2 = performance.now();
    api.setSnips([{ ...snip, params: { ...snip.params, direction: "after" } }]);
    await sleep(700);
    await waitClip();
    report.prepareAfterMs = Math.round(performance.now() - tPrep2);
    await scenario('direction "after", play through', async () => {
      await seek(at - 3);
      await playUntil(at + len + X + 0.5, (len + 10) * 1000);
    });
  } catch (e) {
    report.errors.push(String(e));
    ctx.log(`self-test aborted: ${e}`, "error");
  }

  report.finished = new Date().toISOString();
  report.log = api.getLogs();
  await invoke("lab_write_report", { path: args.out, content: JSON.stringify(report, null, 2) });
  await invoke("lab_exit");
}
