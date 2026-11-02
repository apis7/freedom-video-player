/**
 * A snip-type experiment. The lab feeds every engine the live playback
 * state on each tick; the engine decides what to do (seek, duck volume,
 * play a clip…) and reports through `log`.
 *
 * To try a new snip type: add a file here implementing SnipEngine and
 * register it in ./index.ts.
 */
export interface LabSnip {
  id: string;
  type: string;
  startS: number;
  endS: number;
  /** Type-specific settings (edited in the lab UI via `fields`). */
  params: Record<string, number | string | boolean>;
}

export interface Playback {
  posS: number; // interpolated current position
  durS: number;
  paused: boolean;
  speed: number;
  /** The user's volume (what the engine should restore to). */
  userVolume: number;
  path: string | null;
}

export interface Ctx {
  log: (msg: string, level?: "info" | "warn" | "error") => void;
  seek: (s: number) => Promise<void>;
  /** Set mpv's volume (0–150). Engines that duck audio use this. */
  setVolume: (v: number) => Promise<void>;
  extractAudio: (path: string, startS: number, endS: number) => Promise<ArrayBuffer>;
  audio: AudioContext;
  /** Connect engine audio here (not audio.destination) — the lab's master
   *  output, which the self-test mutes. */
  out: AudioNode;
  /** Live stats shown in the lab sidebar. */
  stat: (key: string, value: string) => void;
}

export interface FieldSpec {
  key: string;
  label: string;
  kind: "number" | "select";
  options?: string[];
  min?: number;
  max?: number;
  step?: number;
  default: number | string;
  help?: string;
}

export interface SnipEngine {
  type: string;
  label: string;
  description: string;
  fields: FieldSpec[];
  /** Called when snips/file change (e.g. pre-render clips). */
  prepare?(snips: LabSnip[], pb: Playback, ctx: Ctx): Promise<void>;
  /** Called ~60×/s and on every position event. */
  tick(snips: LabSnip[], pb: Playback, ctx: Ctx): void;
  /** Stop everything (file change, engine disabled). */
  reset(ctx: Ctx): void;
}
