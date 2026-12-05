// TypeScript mirrors of the Rust profile/fingerprint types.
// Keep in sync with src-tauri/src/profile/format.rs and src-tauri/src/fingerprint/scoring.rs.

export interface Fingerprint {
  filename: string;
  size_bytes: number;
  container: string;
  codec: string;
  duration_ms: number;
  phash_samples: PhashSample[];
}

export interface PhashSample {
  position: number;
  hash: string;
}

export interface ProfileMetadata {
  name: string;
  movie_title: string | null;
  movie_year: number | null;
  version: number;
  notes: string | null;
  /** Unix epoch seconds. */
  created: number;
  /** Unix epoch seconds. */
  modified: number;
  /** Optional URL to the movie's IMDb parental guide page. */
  imdb_url?: string | null;
  /** Override aspect ratio applied to the video. null/undefined = use
   *  video's native. Values are strings like "16:9", "4:3", "2.35:1". */
  aspect_ratio?: string | null;
  /** MAPS rating with FVP filtering applied. */
  maps_filtered?: MapsRating | null;
  /** MAPS rating for the raw movie (no profile). */
  maps_unfiltered?: MapsRating | null;
  movie_director?: string | null;
  movie_stars?: string[];
  movie_plot?: string | null;
  imdb_rating?: number | null;
  imdb_id?: string | null;
  /** Preface shown as scrolling text before the movie plays from the start. */
  agenda_notice?: AgendaNotice | null;
  /** Pseudonym the profile is published under (≤ 64 chars). Absent when unset. */
  author?: string | null;
}

/** The video file the profile was made from (never its name or size). */
export interface SourceDetails {
  width?: number | null;
  height?: number | null;
  duration_ms?: number | null;
  bitrate_bps?: number | null;
  container?: string | null;
  video_codec?: string | null;
  audio_codecs?: string[];
  fps?: number | null;
}

export interface AgendaNotice {
  text: string;
  /** Who wrote it (name + credentials). */
  author?: string | null;
  /** Where in the movie the background music starts. null = silent. */
  music_start_ms?: number | null;
}

export type MapsTier =
  | "family"
  | "teen"
  | "adult"
  | "married_adult"
  | "degrading";

export interface MapsRating {
  tier: MapsTier;
  summary: string;
}

export const MAPS_TIERS: { value: MapsTier; label: string; color: string }[] = [
  { value: "family",        label: "Family",        color: "#22c55e" }, // green
  { value: "teen",          label: "Teen",          color: "#eab308" }, // yellow
  { value: "adult",         label: "Adult",         color: "#f97316" }, // orange
  { value: "married_adult", label: "Married Adult", color: "#ef4444" }, // red
  { value: "degrading",     label: "Degrading",     color: "#1f2937" }, // black-ish
];

export const MAX_MAPS_SUMMARY_LEN = 200;
export const MAX_MOVIE_PLOT_LEN = 5000;
export const MAX_AGENDA_NOTICE_LEN = 20000;
export const MAX_STARS_PER_MOVIE = 10;

export interface TmdbSearchResult {
  tmdb_id: number;
  title: string;
  original_title: string;
  release_year: number | null;
  overview: string;
  poster_url: string | null;
}

export interface TmdbMovieDetails {
  tmdb_id: number;
  imdb_id: string | null;
  title: string;
  release_year: number | null;
  runtime_minutes: number | null;
  vote_average: number | null;
  director: string | null;
  top_cast: string[];
  overview: string;
  poster_url: string | null;
}

/** Audio waveform peaks (one byte per peak, 0..=255 amplitude). Cached as
 *  a sidecar `<stem>.fvp-peaks.bin` and loaded once on file-open in Creator
 *  Mode for the ghost-background render under the snip lane. */
export interface LoadedPeaks {
  peaks_per_second: number;
  duration_ms: number;
  /** Length is roughly duration_ms * peaks_per_second / 1000. */
  peaks: Uint8Array;
}

/** Built-in aspect-ratio presets surfaced in the menu. The empty-string
 *  value maps to libmpv's "no" (clear override). */
export const ASPECT_RATIO_PRESETS: { label: string; value: string }[] = [
  { label: "Auto (video's native)", value: "" },
  { label: "16:9 — widescreen", value: "16:9" },
  { label: "4:3 — classic TV", value: "4:3" },
  { label: "21:9 — ultrawide", value: "21:9" },
  { label: "1.85:1 — flat", value: "1.85:1" },
  { label: "2.35:1 — CinemaScope", value: "2.35:1" },
  { label: "2.39:1 — modern CinemaScope", value: "2.39:1" },
  { label: "1:1 — square", value: "1:1" },
];

export const AUDIO_REPLACE_DEFAULT_CROSSFADE_MS = 1500;

export const MAX_BEEP_DURATION_MS = 3000;
export const BEEP_DEFAULT_FREQ_HZ = 1000;
export const BEEP_DEFAULT_LEVEL_DB = -33;

/** Skip "Crossfade" length. Shortened at runtime if the skip or the
 *  content after it is shorter. Must match the GeniusTV gateway (1.25 s). */
export const SKIP_XFADE_AUDIO_MS = 1250;

export type SnipAction =
  | {
      type: "skip";
      /** "Fade out & in": audio fade across the cut, total ms (half before
       *  the snip, half after) — no skipped audio is heard. 0 / absent =
       *  off. Ignored when `xfade_audio` is set. */
      fade_ms?: number;
      /** "Crossfade": the picture jumps instantly, but the audio from the
       *  start of the skipped span fades out (equal-power cos) while the
       *  audio after the skip fades in (sin) over SKIP_XFADE_AUDIO_MS.
       *  Omitted when false (never write `false`) so re-serialized signed
       *  profiles stay byte-identical. Matches the GeniusTV TV gateway. */
      xfade_audio?: boolean;
    }
  | { type: "silence" }
  | { type: "freeze_frame" }
  | {
      type: "audio_replace";
      from_before: boolean;
      /** Shifts the source range away from the snip in the chosen direction.
       *  from_before: must be ≤ 0 (slide source earlier).
       *  from_after:  must be ≥ 0 (slide source later).
       *  Clamped so source range never overlaps the snip itself. */
      offset_ms: number;
      /** Fade in/out duration at the snip edges. Default 1500ms. */
      crossfade_ms: number;
    }
  | {
      type: "beep";
      /** Sine tone frequency in Hz. Default 1000 Hz (classic censoring beep). */
      freq_hz: number;
      /** Tone level in dB relative to full scale. Default -22 dB (subtle,
       *  audible but not jarring). */
      level_db: number;
    }
  | {
      /** Best-effort dialogue removal — auto-detects channel layout. */
      type: "mute_dialogue";
      mode: MuteDialogueMode;
      /** 0..100 — for stereo_cancel, scales the subtracted amount. */
      intensity: number;
    }
  | {
      /** Garbled/muffled audio that destroys speech intelligibility. */
      type: "audio_blur";
      mode: AudioBlurMode;
      /** 0..100 — preset-specific (lowpass cutoff, grain size, etc.). */
      intensity: number;
    }
  | {
      /** Crop a rectangular region of the frame and zoom-to-fit during
       *  the snip. All four numbers are 0..1 fractions of the source
       *  frame, so the same .free works at any resolution. */
      type: "crop_video";
      x_pct: number;
      y_pct: number;
      w_pct: number;
      h_pct: number;
    };

export type MuteDialogueMode = "auto" | "center_channel" | "stereo_cancel";
export type AudioBlurMode =
  | "muffled"
  | "garbled_grain"
  | "garbled_phase"
  | "garbled_slice";

export const MUTE_DIALOGUE_MODE_LABELS: Record<MuteDialogueMode, string> = {
  auto: "Auto (recommended)",
  center_channel: "Drop center channel (5.1/7.1)",
  stereo_cancel: "Stereo center-cancel",
};
export const AUDIO_BLUR_MODE_LABELS: Record<AudioBlurMode, string> = {
  muffled: "Muffled (lowpass + reverb)",
  garbled_grain: "Garbled — modulation",
  garbled_phase: "Garbled — phase scramble",
  garbled_slice: "Garbled — slice & reverse",
};
export const AUDIO_BLUR_MODE_DESCRIPTIONS: Record<AudioBlurMode, string> = {
  muffled:
    "Heavy lowpass + reverb. Sounds like dialogue through a wall — most natural; least obvious as an effect. Music character largely survives.",
  garbled_grain:
    "Aggressive modulation (vibrato + flanger + chorus). Speech becomes drunken nonsense; music smears.",
  garbled_phase:
    "FFT phase scramble. The original timbre and loudness are preserved, but the time structure that conveys words is gone. Very textural.",
  garbled_slice:
    "200 ms slices, alternating reversed/forward. Sounds like rewind stutter. Pre-rendered on file open (you'll see a brief 'Preparing audio…' indicator the first time) then plays back instantly.",
};

export interface Snip {
  id: string;
  start_ms: number;
  end_ms: number;
  categories: string[];
  action: SnipAction;
  group_id: string | null;
  note: string | null;
}

export interface SnipGroup {
  id: string;
  name: string;
}

/** A timeline flag as stored in a .free file (snake_case, mirrors Rust). */
export interface FlagDto {
  ms: number;
  name: string;
  category: string;
  keyword: string;
  subtitle_text: string;
  linked_snip_id: string | null;
}

/** App flag (camelCase) ⇄ file flag (snake_case). */
export function flagsToDto(
  flags: { ms: number; name: string; category: string; keyword: string; subtitleText: string; linkedSnipId: string | null }[],
): FlagDto[] {
  return flags.map((f) => ({
    ms: Math.round(f.ms),
    name: f.name.slice(0, 200),
    category: f.category.slice(0, 200),
    keyword: f.keyword.slice(0, 200),
    subtitle_text: f.subtitleText.slice(0, 2000),
    linked_snip_id: f.linkedSnipId,
  }));
}
export function flagsFromDto(dto: FlagDto[] | undefined | null) {
  return (dto ?? []).map((f) => ({
    ms: f.ms,
    name: f.name,
    category: f.category ?? "",
    keyword: f.keyword ?? "",
    subtitleText: f.subtitle_text ?? "",
    linkedSnipId: f.linked_snip_id ?? null,
  }));
}

export interface Payload {
  fingerprint: Fingerprint;
  metadata: ProfileMetadata;
  snips: Snip[];
  groups: SnipGroup[];
  /** Optional in older .free files (Rust uses serde(default)). */
  markers: Marker[];
  /** AutoSnip / Search-and-Flag flags. Absent in older files and when empty. */
  flags?: FlagDto[];
  /** Creator "work stop" (where editing stopped). Absent when unset. */
  work_stop_ms?: number | null;
  /** Unix seconds when marked 100% complete. Absent when not complete. */
  completed_at?: number | null;
  /** Append-only edit log keyed off the local Settings author handle.
   *  Optional in older .free files; new exports always include the
   *  current edit as the latest entry. */
  authorship_history: AuthorshipEvent[];
  /** Clean-subtitles exceptions (words the author let through). Absent when none. */
  subtitle_allows?: SubtitleAllow[];
  /** The video file the profile was made from. Absent in older files. */
  source?: SourceDetails | null;
}

/** "Let this word through" for Clean subtitles: matched by word + time
 *  (within a few seconds), so it works with similar subtitle files too. */
export interface SubtitleAllow {
  /** When the word is spoken, ms on the video timeline. */
  ms: number;
  /** The word or phrase, lower-cased. */
  word: string;
}

export interface AuthorshipEvent {
  /** Unix epoch seconds. */
  at: number;
  /** null = anonymous edit (no handle configured in Settings). */
  handle: string | null;
  kind: "created" | "modified";
}

export const MAX_AUTHOR_HANDLE_LEN = 64;

export interface Marker {
  ms: number;
  name: string;
}

export interface FreeFile {
  schema: number;
  signature: string | null;
  pubkey: string | null;
  uploader: string | null;
  payload: Payload;
}

export type MatchQuality = "no_match" | "weak" | "soft" | "exact";

export interface MatchScore {
  quality: MatchQuality;
  reasons: string[];
}

export interface MatchResult {
  path: string;
  profile: FreeFile;
  score: MatchScore;
}
