import { invoke } from "@tauri-apps/api/core";
import type { Snip } from "./types";

export interface PlayerState {
  position: number;
  duration: number;
  paused: boolean;
  volume: number;
  muted: boolean;
  has_file: boolean;
  speed: number;
}

export interface Chapter {
  index: number;
  title: string;
  time: number;
  current: boolean;
}

export const playback = {
  /** `gen`: increasing open generation — the backend skips a load a newer
   *  open has overtaken (see openVideoPath). */
  openFile: (path: string, gen?: number) => invoke<void>("open_file", { path, gen }),
  play: () => invoke<void>("play"),
  pause: () => invoke<void>("pause"),
  togglePause: () => invoke<boolean>("toggle_pause"),
  setPlayDirection: (direction: "forward" | "backward") =>
    invoke<void>("set_play_direction", { direction }),
  getPlayDirection: () => invoke<"forward" | "backward">("get_play_direction"),
  /** Override video aspect ratio. Pass empty string to clear (use native). */
  setAspectRatio: (value: string) =>
    invoke<void>("set_aspect_ratio", { value }),
  /** Audio-replace engine: cut a time range of a file to WAV bytes. */
  extractAudioClip: (path: string, start: number, end: number) =>
    invoke<ArrayBuffer>("extract_audio_clip", { path, start, end }),
  /** Duck the movie's audio (dB ≤ 0) without changing the user volume. */
  setVolumeGain: (db: number) => invoke<void>("set_volume_gain", { db }),
  audioReplaceLog: (msg: string) => invoke<void>("audio_replace_log", { msg }),
  setVolume: (volume: number) => invoke<void>("set_volume", { volume }),
  setMuted: (muted: boolean) => invoke<void>("set_muted", { muted }),
  setSpeed: (rate: number) => invoke<void>("set_speed", { rate }),
  seek: (seconds: number) => invoke<void>("seek", { seconds }),
  /** Keyframe seek for live scrubbing (seek-bar drag); exact seek on release. */
  seekKeyframe: (seconds: number) => invoke<void>("seek_keyframe", { seconds }),
  frameStepForward: () => invoke<void>("frame_step_forward"),
  frameStepBack: () => invoke<void>("frame_step_back"),
  stop: () => invoke<void>("stop"),
  screenshot: () => invoke<string>("screenshot"),
  getState: () => invoke<PlayerState>("get_state"),

  // ── Player-mode adjustments (VLC / MPC-HC parity) ──
  /** Subtitle timing offset in seconds (+ = subs later). */
  setSubDelay: (seconds: number) => invoke<void>("set_sub_delay", { seconds }),
  /** Audio timing offset in seconds (+ = audio later). */
  setAudioDelay: (seconds: number) => invoke<void>("set_audio_delay", { seconds }),
  /** Absolute video rotation (0/90/180/270). */
  setVideoRotate: (degrees: number) => invoke<void>("set_video_rotate", { degrees }),
  /** Colour equalizer: kind ∈ brightness|contrast|gamma|saturation|hue, value -100..100. */
  setVideoEq: (kind: string, value: number) => invoke<void>("set_video_eq", { kind, value }),
  /** Subtitle font scale multiplier. */
  setSubScale: (scale: number) => invoke<void>("set_sub_scale", { scale }),
  /** Subtitle vertical position (0=top .. 100=bottom, up to 150). */
  setSubPos: (pos: number) => invoke<void>("set_sub_pos", { pos }),
  /** "Night mode" — audio dynamic-range compression on/off. */
  setNightMode: (on: boolean) => invoke<void>("set_night_mode", { on }),
  /** Snapshot the current file's chapter list. */
  chapters: () => invoke<Chapter[]>("chapters"),
  /** Jump chapters relative to the current one (+1 / -1). */
  chapterSeek: (delta: number) => invoke<void>("chapter_seek", { delta }),
  /** Playable media files in the same folder (sorted) — builds the queue. */
  listSiblingMedia: (path: string) => invoke<string[]>("list_sibling_media", { path }),

  /** Build & apply the audio-replace overlay graph from the supplied snips.
   *  Triggers a file reload behind the scenes. Resolves to `true` if a graph
   *  was actually applied, `false` if there was nothing to apply (cleared). */
  applyAudioOverlay: (snips: Snip[], fileDurationMs: number) =>
    invoke<boolean>("apply_audio_overlay", {
      snips,
      fileDurationMs,
    }),

  /** Tear down the overlay without rebuilding from snips. */
  clearAudioOverlay: () => invoke<void>("clear_audio_overlay"),
};
