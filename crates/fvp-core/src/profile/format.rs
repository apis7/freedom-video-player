//! `.free` file schema. Versioned. Signed via Ed25519 over the canonical
//! serialization of the `payload` field (see `signing.rs`).

use serde::{Deserialize, Serialize};

/// Current schema version. Bump on any breaking change.
pub const SCHEMA_VERSION: u32 = 1;

/// Top-level `.free` file structure. Persisted as JSON.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct FreeFile {
    pub schema: u32,
    /// Base64-encoded Ed25519 signature over the canonical bytes of `payload`.
    /// `None` for unsigned local profiles.
    pub signature: Option<String>,
    /// Base64-encoded Ed25519 verifying key. `None` for unsigned.
    pub pubkey: Option<String>,
    /// Optional uploader handle (only set if signed with a registered key).
    pub uploader: Option<String>,
    pub payload: Payload,
}

/// Everything inside the signature envelope.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Payload {
    pub fingerprint: Fingerprint,
    pub metadata: ProfileMetadata,
    pub snips: Vec<Snip>,
    pub groups: Vec<SnipGroup>,
    /// User-defined named markers on the timeline. `#[serde(default)]` so
    /// older `.free` files (pre-marker schema) load with an empty list.
    #[serde(default)]
    pub markers: Vec<Marker>,
    /// AutoSnip / Search-and-Flag flags on the timeline. Omitted when empty
    /// so (a) older readers are unaffected and (b) re-serializing a signed
    /// profile that predates flags produces identical bytes (signature
    /// still verifies).
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub flags: Vec<Flag>,
    /// Creator "work stop" — where the author stopped editing, so they
    /// know where to pick back up. At most one. Omitted when unset.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub work_stop_ms: Option<u64>,
    /// Unix seconds when the author marked this profile 100% complete.
    /// Omitted when not complete.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub completed_at: Option<u64>,
    /// Append-only log of author edits — every save tacks on an entry if
    /// the (handle, day) tuple doesn't match the last one (dedup keeps
    /// the log short). Trivially altered by anyone with a text editor,
    /// so think of this as a courtesy "who's been touching this file?"
    /// not a tamper-proof audit trail. `#[serde(default)]` so older
    /// `.free` files (pre-history schema) load with an empty list.
    #[serde(default)]
    pub authorship_history: Vec<AuthorshipEvent>,
    /// Clean-subtitles exceptions: words the author reviewed and chose to
    /// let through (e.g. a reverent "Thank God"). Matched by word + time
    /// with a few seconds' tolerance, so they also apply to a different
    /// subtitle file with similar timing. Omitted from the JSON when empty
    /// so older signed profiles re-serialize byte-identically.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub subtitle_allows: Vec<SubtitleAllow>,
    /// The video file the profile was made from (resolution, length,
    /// bitrate, format, codecs, frame rate). Omitted when unset so older
    /// signed profiles re-serialize byte-identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub source: Option<SourceDetails>,
}

/// One "let this word through" decision for Clean subtitles.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SubtitleAllow {
    /// Where the word is spoken, in ms on the video timeline.
    pub ms: u64,
    /// The word or phrase as it appears in the subtitle (lower-cased).
    pub word: String,
}

/// One entry in the `authorship_history` log. The handle is the author's
/// chosen alias (configured in Settings); `None` means "anonymous edit"
/// from a user who hasn't set one. The `kind` is "created" for the very
/// first entry on a brand-new profile, "modified" for everything after.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AuthorshipEvent {
    /// Unix epoch seconds.
    pub at: u64,
    pub handle: Option<String>,
    pub kind: AuthorshipKind,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(rename_all = "snake_case")]
pub enum AuthorshipKind {
    Created,
    Modified,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Marker {
    pub ms: u64,
    pub name: String,
}

/// A timeline flag from AutoSnip / Search-and-Flag: "this subtitle line
/// matched <keyword>". Optional link to the snip AutoSnip created for it.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Flag {
    pub ms: u64,
    pub name: String,
    #[serde(default)]
    pub category: String,
    #[serde(default)]
    pub keyword: String,
    #[serde(default)]
    pub subtitle_text: String,
    #[serde(default)]
    pub linked_snip_id: Option<String>,
}

/// File-to-profile matching fingerprint (see directives.md "File-to-Profile matching").
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Fingerprint {
    pub filename: String,
    pub size_bytes: u64,
    /// libmpv-reported container short name, e.g. "matroska".
    pub container: String,
    /// libmpv-reported video codec, e.g. "hevc".
    pub codec: String,
    pub duration_ms: u64,
    /// Perceptual hashes sampled at fixed % marks of duration.
    pub phash_samples: Vec<PhashSample>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct PhashSample {
    /// Sample position, 0.0–1.0 (fraction of total duration).
    pub position: f64,
    /// Base64-encoded pHash bytes.
    pub hash: String,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct ProfileMetadata {
    /// Profile name as the author sees it ("Family Friendly", "No Filler", etc.).
    pub name: String,
    /// Optional movie metadata for sharing-site discovery.
    pub movie_title: Option<String>,
    pub movie_year: Option<u32>,
    /// Profile version. Increment on edits worth surfacing as an update.
    pub version: u32,
    pub notes: Option<String>,
    /// Unix epoch seconds.
    pub created: u64,
    pub modified: u64,
    /// Optional URL to the movie's IMDb parental guide. The Profile Creator
    /// surfaces this as a one-click reference for the categorization pass.
    /// `#[serde(default)]` so older `.free` files (pre–IMDb-link schema)
    /// load with `None`.
    #[serde(default)]
    pub imdb_url: Option<String>,
    /// Override aspect ratio applied to the video. `None` (or "auto")
    /// means use the video's native ratio. Values are strings libmpv
    /// understands as `video-aspect-override` — e.g. "16:9", "4:3",
    /// "2.35:1", "1.85:1", "21:9", "1:1". Persisted in the profile so
    /// users who set "this movie is mastered wrong, force 2.35:1" once
    /// get it back automatically on every reopen.
    #[serde(default)]
    pub aspect_ratio: Option<String>,
    /// MAPS rating — Media Audience Prudence Standard — for the movie
    /// played WITH this profile applied. `None` means the profile
    /// author hasn't rated it yet. The crowdsourced server rating
    /// (when the FVP sharing site exists) overrides this on display
    /// but is NOT stored locally; this field is always the embedded
    /// author rating.
    #[serde(default)]
    pub maps_filtered: Option<MapsRating>,
    /// MAPS rating for the RAW movie (no FVP profile applied). Lets
    /// users see "this movie is X without filtering, Y with the profile"
    /// at a glance.
    #[serde(default)]
    pub maps_unfiltered: Option<MapsRating>,
    /// Movie director name. ≤ 200 chars.
    #[serde(default)]
    pub movie_director: Option<String>,
    /// Top-billed cast members. ≤ 10 entries, each ≤ 200 chars.
    #[serde(default)]
    pub movie_stars: Vec<String>,
    /// Plot summary. ≤ 5000 chars.
    #[serde(default)]
    pub movie_plot: Option<String>,
    /// IMDb rating (0.0-10.0). Populated from TMDb's `vote_average`
    /// on auto-fill; user can override manually.
    #[serde(default)]
    pub imdb_rating: Option<f64>,
    /// IMDb identifier, e.g. "tt0117500". Stored so the eventual
    /// sharing site can cross-reference ratings across sources.
    #[serde(default)]
    pub imdb_id: Option<String>,
    /// Agenda Notice — a preface shown as scrolling text before the movie
    /// plays from the start, warning viewers about the film's agenda.
    /// Omitted from the JSON when unset so older signed profiles
    /// re-serialize byte-identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agenda_notice: Option<AgendaNotice>,
    /// The pseudonym the profile is published under (defaults to the
    /// app's Settings "Author handle"). ≤ `MAX_AUTHOR_HANDLE_LEN` chars, no
    /// control characters. Omitted when unset so older signed profiles
    /// re-serialize byte-identically.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub author: Option<String>,
}

/// Technical details of the video file the profile was made from, so
/// someone with another copy can compare. Never the file name or size
/// (copy-specific; the Hub strips those). Every field is optional: the
/// app fills what libmpv reports.
#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq)]
pub struct SourceDetails {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub width: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub height: Option<u32>,
    /// Exact length in ms.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Overall bitrate, bits per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub bitrate_bps: Option<u64>,
    /// Container / format, e.g. "matroska".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub container: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub video_codec: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub audio_codecs: Vec<String>,
    /// Frames per second.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fps: Option<f64>,
}

/// Preface text + optional music taken from the movie itself (usually the
/// credits score), played under the scrolling text.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct AgendaNotice {
    /// The notice body. ≤ 20000 chars.
    pub text: String,
    /// Who wrote it (name + credentials). ≤ 200 chars.
    #[serde(default)]
    pub author: Option<String>,
    /// Where in the movie the background music starts, in ms. `None` = silent.
    #[serde(default)]
    pub music_start_ms: Option<u64>,
}

/// MAPS — Media Audience Prudence Standard — tier + summary.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct MapsRating {
    pub tier: MapsTier,
    /// Short free-text explanation of WHY it's at this tier.
    /// ≤ `MAX_MAPS_SUMMARY_LEN` chars.
    pub summary: String,
}

#[derive(Debug, Clone, Copy, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum MapsTier {
    Family,
    Teen,
    Adult,
    MarriedAdult,
    Degrading,
}

/// A single edit decision. See directives.md for action semantics.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Snip {
    pub id: String,
    pub start_ms: u64,
    pub end_ms: u64,
    pub categories: Vec<String>,
    pub action: SnipAction,
    pub group_id: Option<String>,
    pub note: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(tag = "type", rename_all = "snake_case")]
pub enum SnipAction {
    /// Jump past the snip. `fade_ms` > 0 softens the cut: the audio fades
    /// out over the last half of that time before the snip and back in over
    /// the first half after it (the faded stretch reaches just outside the
    /// snip on both sides). 0 = hard cut. Omitted from the JSON when 0 so
    /// existing signed profiles serialize unchanged.
    ///
    /// `xfade_audio` (optional, default false, omitted when false) is the
    /// other style, a true crossfade: the audio of the first X ms of the
    /// skipped span keeps playing and fades out (equal-power cos curve)
    /// while the audio after the skip fades in (sin curve). X = 1250 ms,
    /// shortened when the skip itself or the content after it is shorter.
    /// Matches the GeniusTV gateway. When set, `fade_ms` is ignored.
    Skip {
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        xfade_audio: bool,
        #[serde(default, skip_serializing_if = "is_zero_u32")]
        fade_ms: u32,
    },
    Silence,
    FreezeFrame,
    /// Audio-replace: copy audio from a region adjacent to the snip and
    /// crossfade it over the snip. Length auto-calculated from snip length.
    ///
    /// - `from_before` true → source range is just before the snip start.
    ///   false → source range is just after the snip end.
    /// - `offset_ms` shifts the source range away from the snip in the
    ///   chosen direction. For from_before this should be ≤ 0 (slides earlier),
    ///   for from_after ≥ 0 (slides later). Frontend clamps so the source
    ///   range can never overlap the snip itself.
    /// - `crossfade_ms` is the fade in/out duration at the snip's edges.
    ///   Default 1500 ms.
    ///
    /// NOTE: as of v0.1 the runtime degrades audio-replace to Skip because
    /// proper audio overlay needs ffmpeg/lavfi-complex work. These settings
    /// ARE persisted in .free files so they're ready when overlay lands.
    AudioReplace {
        from_before: bool,
        #[serde(default)]
        offset_ms: i32,
        #[serde(default = "default_crossfade_ms")]
        crossfade_ms: u32,
    },
    /// Beep: mute original audio for the snip window and overlay a subtle
    /// sine tone (think "radio broadcast bleep"). Video keeps playing
    /// normally. The runtime enforces a 3-second cap on Beep snips — the
    /// frontend warns the user when designating a longer snip as Beep and
    /// shortens it from the END (start stays put).
    ///
    /// Defaults: 1000 Hz, -22 dB (subtle, not jarring). Adjustable per snip.
    Beep {
        #[serde(default = "default_beep_freq_hz")]
        freq_hz: u32,
        #[serde(default = "default_beep_level_db")]
        level_db: i32,
    },
    /// Attempt to remove/mute dialogue. Best-effort — works well on 5.1+
    /// with a discrete center channel, decently on stereo with centered
    /// dialogue, fails outright on mono. The runtime auto-detects the
    /// channel layout and picks an appropriate FFmpeg filter.
    ///
    /// - `mode`:
    ///     "auto"           → backend picks center_channel for 5.1+,
    ///                        stereo_cancel for stereo, silence for mono.
    ///     "center_channel" → force the multichannel path even on stereo
    ///                        (will silently fall back if the source has
    ///                        no center channel).
    ///     "stereo_cancel"  → force L-R / R-L subtraction.
    /// - `intensity`: 0..=100. For stereo_cancel, scales the subtracted
    ///   amount (100 = full subtract, 50 = half-subtract). For center
    ///   channel, currently ignored (mute is binary). Left in the schema
    ///   so a future "duck instead of mute" mode can use it.
    MuteDialogue {
        #[serde(default = "default_mute_dialogue_mode")]
        mode: String,
        #[serde(default = "default_mute_dialogue_intensity")]
        intensity: u8,
    },
    /// Garbled/muffled audio — destroys speech intelligibility while
    /// preserving the soundscape. Three flavors:
    ///
    /// - "muffled"        → heavy lowpass + reverb. Sounds like dialogue
    ///                      through a wall. Most natural; least obvious
    ///                      as an effect.
    /// - "garbled_grain"  → 50 ms granular reversal. Foreign-language
    ///                      vibe. Loudness contour preserved; phonemes
    ///                      destroyed.
    /// - "garbled_phase"  → FFT phase scramble. Spectral envelope
    ///                      preserved; temporal structure obliterated.
    ///
    /// `intensity` (0..=100) scales the effect strength. For muffled:
    /// the lowpass cutoff slides 1600Hz → 300Hz as intensity goes 0→100.
    /// For granular: grain size slides 20ms → 100ms. For phase: how much
    /// of the phase is randomized vs. preserved.
    AudioBlur {
        #[serde(default = "default_audio_blur_mode")]
        mode: String,
        #[serde(default = "default_audio_blur_intensity")]
        intensity: u8,
    },
    /// Crop a rectangular region of the video frame for the duration of
    /// the snip. All four fields are fractions of the source frame in
    /// the range 0.0..=1.0 — resolution-independent so the same .free
    /// works for 1080p, 4K, etc. The cropped region is scaled to the
    /// player area (zoom-to-fit) so the visible image stays the same
    /// size; outside the snip window, the video plays uncropped.
    ///
    /// Schema invariants enforced by validate():
    ///   - 0.0 <= x_pct, y_pct < 1.0
    ///   - 0.0 < w_pct, h_pct <= 1.0
    ///   - x_pct + w_pct <= 1.0, y_pct + h_pct <= 1.0
    ///   - w_pct * h_pct >= 0.01  (no zero-area / sliver crops)
    CropVideo {
        x_pct: f32,
        y_pct: f32,
        w_pct: f32,
        h_pct: f32,
    },
}

fn default_crossfade_ms() -> u32 {
    1500
}
fn default_beep_freq_hz() -> u32 {
    1000
}
fn default_beep_level_db() -> i32 {
    -33
}
fn default_mute_dialogue_mode() -> String {
    "auto".into()
}
fn default_mute_dialogue_intensity() -> u8 {
    100
}
fn default_audio_blur_mode() -> String {
    "muffled".into()
}
fn default_audio_blur_intensity() -> u8 {
    70
}

pub const MUTE_DIALOGUE_MODES: &[&str] = &["auto", "center_channel", "stereo_cancel"];
pub const AUDIO_BLUR_MODES: &[&str] = &[
    "muffled",
    "garbled_grain",
    "garbled_phase",
    // "garbled_slice" → 200ms slices, odd-indexed reversed. NOT applied
    // by the realtime lavfi pipeline (areverse is stream-incompatible).
    // Handled offline by the audio_slice precompute module: a per-snip
    // WAV is built on file open and swapped in via the audio_replace
    // overlay machinery.
    "garbled_slice",
];

/// Hard cap on Beep snip duration. Enforced by the frontend's action picker
/// (which offers to shorten longer snips) and by the apply engine as a
/// safety net.
pub const MAX_BEEP_DURATION_MS: u64 = 3000;

// ────────────────────────────────────────────────────────────────────────
// Validation limits — enforced at load-time in `validate()`. These exist
// so a maliciously-crafted `.free` (or just one written by a buggy tool)
// can't OOM us, run pathological filter expressions, or smuggle URL/HTML
// payloads through the UI. None of these are arbitrary — they're each
// generous enough that legitimate profiles never hit them.
// ────────────────────────────────────────────────────────────────────────

pub const MAX_FREE_FILE_BYTES: u64 = 10 * 1024 * 1024; // 10 MB
pub const MAX_SNIPS_PER_PROFILE: usize = 10_000;
pub const MAX_MARKERS_PER_PROFILE: usize = 10_000;
pub const MAX_GROUPS_PER_PROFILE: usize = 1_000;
pub const MAX_PROFILE_NAME_LEN: usize = 500;
pub const MAX_PROFILE_NOTES_LEN: usize = 50_000;
pub const MAX_SNIP_NOTE_LEN: usize = 50_000;
pub const MAX_CATEGORY_LEN: usize = 200;
pub const MAX_CATEGORIES_PER_SNIP: usize = 64;
pub const MAX_URL_LEN: usize = 2_000;
pub const MAX_GROUP_NAME_LEN: usize = 200;
pub const MAX_MARKER_NAME_LEN: usize = 200;
pub const MAX_FILENAME_LEN: usize = 1_000;
pub const MAX_AUTHORSHIP_EVENTS: usize = 1_000;
pub const MAX_SUBTITLE_ALLOWS: usize = 5_000;
pub const MAX_SUBTITLE_ALLOW_WORD_LEN: usize = 100;
pub const MAX_AUTHOR_HANDLE_LEN: usize = 64;
pub const MAX_SOURCE_FIELD_LEN: usize = 100;
pub const MAX_SOURCE_AUDIO_CODECS: usize = 32;
pub const MAX_MAPS_SUMMARY_LEN: usize = 200;
pub const MAX_MOVIE_PLOT_LEN: usize = 5_000;
pub const MAX_AGENDA_NOTICE_LEN: usize = 20_000;
pub const MAX_PERSON_NAME_LEN: usize = 200;
pub const MAX_STARS_PER_MOVIE: usize = 10;
pub const MAX_IMDB_ID_LEN: usize = 32;

/// Audio-replace value ranges. Crossfade is bounded so it can't span
/// minutes; offset is bounded to ±5 minutes so the source range stays
/// in a sensible neighborhood of the snip.
pub const MAX_AUDIO_REPLACE_CROSSFADE_MS: u32 = 30_000;
pub const MIN_AUDIO_REPLACE_OFFSET_MS: i32 = -300_000;
pub const MAX_AUDIO_REPLACE_OFFSET_MS: i32 = 300_000;

/// Beep value ranges. Frequency caps stay inside human-audible bounds;
/// level cap prevents accidental ear-blasting from a hostile profile.
pub const MIN_BEEP_FREQ_HZ: u32 = 20;
pub const MAX_BEEP_FREQ_HZ: u32 = 20_000;
pub const MIN_BEEP_LEVEL_DB: i32 = -60;
pub const MAX_BEEP_LEVEL_DB: i32 = 0;

/// Errors produced when a deserialized `FreeFile` fails post-parse
/// validation. The variant carries enough context to surface a useful
/// error to the user in the UI.
#[derive(Debug, thiserror::Error)]
pub enum ValidationError {
    #[error("file too large: {actual} bytes (max {max})")]
    FileTooLarge { actual: u64, max: u64 },
    #[error("too many snips: {actual} (max {max})")]
    TooManySnips { actual: usize, max: usize },
    #[error("too many markers: {actual} (max {max})")]
    TooManyMarkers { actual: usize, max: usize },
    #[error("too many groups: {actual} (max {max})")]
    TooManyGroups { actual: usize, max: usize },
    #[error("field \"{field}\" too long: {actual} chars (max {max})")]
    FieldTooLong { field: String, actual: usize, max: usize },
    #[error("snip {snip_id}: invalid time range (start={start_ms}, end={end_ms})")]
    InvalidSnipRange { snip_id: String, start_ms: u64, end_ms: u64 },
    #[error("snip {snip_id}: too many categories ({actual}, max {max})")]
    TooManyCategories { snip_id: String, actual: usize, max: usize },
    #[error("snip {snip_id}: audio-replace value out of range ({reason})")]
    AudioReplaceOutOfRange { snip_id: String, reason: String },
    #[error("snip {snip_id}: beep value out of range ({reason})")]
    BeepOutOfRange { snip_id: String, reason: String },
    #[error("imdb_url must start with https:// and reference imdb.com (got {url:?})")]
    BadImdbUrl { url: String },
    #[error("field \"{field}\" has an invalid value")]
    InvalidValue { field: String },
}

impl FreeFile {
    /// Post-parse validation. Call after `serde_json::from_str` on any
    /// profile that came from outside this process — file load, IPC,
    /// downloaded payload, etc. Returns `Ok(())` if the profile is safe
    /// to operate on, or a `ValidationError` describing the first
    /// problem found.
    pub fn validate(&self) -> Result<(), ValidationError> {
        let p = &self.payload;

        // Top-level collection caps.
        if p.snips.len() > MAX_SNIPS_PER_PROFILE {
            return Err(ValidationError::TooManySnips {
                actual: p.snips.len(),
                max: MAX_SNIPS_PER_PROFILE,
            });
        }
        if p.markers.len() > MAX_MARKERS_PER_PROFILE {
            return Err(ValidationError::TooManyMarkers {
                actual: p.markers.len(),
                max: MAX_MARKERS_PER_PROFILE,
            });
        }
        if p.groups.len() > MAX_GROUPS_PER_PROFILE {
            return Err(ValidationError::TooManyGroups {
                actual: p.groups.len(),
                max: MAX_GROUPS_PER_PROFILE,
            });
        }

        // Metadata field lengths.
        check_field_len("metadata.name", &p.metadata.name, MAX_PROFILE_NAME_LEN)?;
        if let Some(s) = &p.metadata.notes {
            check_field_len("metadata.notes", s, MAX_PROFILE_NOTES_LEN)?;
        }
        if let Some(s) = &p.metadata.movie_title {
            check_field_len("metadata.movie_title", s, MAX_PROFILE_NAME_LEN)?;
        }
        if let Some(s) = &p.metadata.imdb_url {
            check_field_len("metadata.imdb_url", s, MAX_URL_LEN)?;
            validate_imdb_url(s)?;
        }
        if let Some(s) = &p.metadata.aspect_ratio {
            // Aspect ratio strings are tiny ("21:9", "2.35:1"). Cap at 32
            // chars as a sanity check; the libmpv property would reject
            // garbage anyway, but we don't want to forward megabytes.
            check_field_len("metadata.aspect_ratio", s, 32)?;
        }
        // MAPS ratings — summary length, sane IMDb rating range.
        if let Some(r) = &p.metadata.maps_filtered {
            check_field_len("metadata.maps_filtered.summary", &r.summary, MAX_MAPS_SUMMARY_LEN)?;
        }
        if let Some(r) = &p.metadata.maps_unfiltered {
            check_field_len("metadata.maps_unfiltered.summary", &r.summary, MAX_MAPS_SUMMARY_LEN)?;
        }
        if let Some(s) = &p.metadata.movie_director {
            check_field_len("metadata.movie_director", s, MAX_PERSON_NAME_LEN)?;
        }
        if p.metadata.movie_stars.len() > MAX_STARS_PER_MOVIE {
            return Err(ValidationError::FieldTooLong {
                field: "metadata.movie_stars".to_string(),
                actual: p.metadata.movie_stars.len(),
                max: MAX_STARS_PER_MOVIE,
            });
        }
        for s in &p.metadata.movie_stars {
            check_field_len("metadata.movie_stars[]", s, MAX_PERSON_NAME_LEN)?;
        }
        if let Some(s) = &p.metadata.movie_plot {
            check_field_len("metadata.movie_plot", s, MAX_MOVIE_PLOT_LEN)?;
        }
        if let Some(n) = &p.metadata.agenda_notice {
            check_field_len("metadata.agenda_notice.text", &n.text, MAX_AGENDA_NOTICE_LEN)?;
            if let Some(a) = &n.author {
                check_field_len("metadata.agenda_notice.author", a, MAX_PERSON_NAME_LEN)?;
            }
        }
        if let Some(r) = p.metadata.imdb_rating {
            if !(0.0..=10.0).contains(&r) || r.is_nan() {
                return Err(ValidationError::FieldTooLong {
                    field: "metadata.imdb_rating".to_string(),
                    actual: r as usize,
                    max: 10,
                });
            }
        }
        if let Some(s) = &p.metadata.imdb_id {
            check_field_len("metadata.imdb_id", s, MAX_IMDB_ID_LEN)?;
        }
        if let Some(a) = &p.metadata.author {
            check_field_len("metadata.author", a, MAX_AUTHOR_HANDLE_LEN)?;
            if a.chars().any(char::is_control) {
                return Err(ValidationError::InvalidValue { field: "metadata.author".into() });
            }
        }
        if let Some(src) = &p.source {
            for (field, v) in [("source.container", &src.container), ("source.video_codec", &src.video_codec)] {
                if let Some(v) = v {
                    check_field_len(field, v, MAX_SOURCE_FIELD_LEN)?;
                }
            }
            if src.audio_codecs.len() > MAX_SOURCE_AUDIO_CODECS {
                return Err(ValidationError::FieldTooLong {
                    field: "source.audio_codecs".into(),
                    actual: src.audio_codecs.len(),
                    max: MAX_SOURCE_AUDIO_CODECS,
                });
            }
            for c in &src.audio_codecs {
                check_field_len("source.audio_codecs[]", c, MAX_SOURCE_FIELD_LEN)?;
            }
            if let Some(f) = src.fps {
                if !f.is_finite() || !(0.0..=1000.0).contains(&f) {
                    return Err(ValidationError::InvalidValue { field: "source.fps".into() });
                }
            }
            for (field, v) in [("source.width", src.width), ("source.height", src.height)] {
                if v.is_some_and(|v| v > 100_000) {
                    return Err(ValidationError::InvalidValue { field: field.into() });
                }
            }
        }

        // Fingerprint sanity.
        check_field_len(
            "fingerprint.filename",
            &p.fingerprint.filename,
            MAX_FILENAME_LEN,
        )?;
        check_field_len(
            "fingerprint.container",
            &p.fingerprint.container,
            MAX_FILENAME_LEN,
        )?;
        check_field_len(
            "fingerprint.codec",
            &p.fingerprint.codec,
            MAX_FILENAME_LEN,
        )?;

        // Snip validation.
        for snip in &p.snips {
            if snip.end_ms <= snip.start_ms {
                return Err(ValidationError::InvalidSnipRange {
                    snip_id: snip.id.clone(),
                    start_ms: snip.start_ms,
                    end_ms: snip.end_ms,
                });
            }
            if snip.categories.len() > MAX_CATEGORIES_PER_SNIP {
                return Err(ValidationError::TooManyCategories {
                    snip_id: snip.id.clone(),
                    actual: snip.categories.len(),
                    max: MAX_CATEGORIES_PER_SNIP,
                });
            }
            for cat in &snip.categories {
                check_field_len("snip.category", cat, MAX_CATEGORY_LEN)?;
            }
            if let Some(note) = &snip.note {
                check_field_len("snip.note", note, MAX_SNIP_NOTE_LEN)?;
            }
            validate_action(&snip.id, &snip.action)?;
        }

        // Groups + markers.
        for g in &p.groups {
            check_field_len("group.name", &g.name, MAX_GROUP_NAME_LEN)?;
        }
        for m in &p.markers {
            check_field_len("marker.name", &m.name, MAX_MARKER_NAME_LEN)?;
        }
        if p.flags.len() > MAX_MARKERS_PER_PROFILE {
            return Err(ValidationError::FieldTooLong {
                field: "flags".to_string(),
                actual: p.flags.len(),
                max: MAX_MARKERS_PER_PROFILE,
            });
        }
        for f in &p.flags {
            check_field_len("flag.name", &f.name, MAX_MARKER_NAME_LEN)?;
            check_field_len("flag.category", &f.category, MAX_CATEGORY_LEN)?;
            check_field_len("flag.keyword", &f.keyword, MAX_CATEGORY_LEN)?;
            check_field_len("flag.subtitle_text", &f.subtitle_text, MAX_SNIP_NOTE_LEN)?;
        }

        // Clean-subtitles exceptions.
        if p.subtitle_allows.len() > MAX_SUBTITLE_ALLOWS {
            return Err(ValidationError::FieldTooLong {
                field: "subtitle_allows".to_string(),
                actual: p.subtitle_allows.len(),
                max: MAX_SUBTITLE_ALLOWS,
            });
        }
        for a in &p.subtitle_allows {
            check_field_len("subtitle_allows[].word", &a.word, MAX_SUBTITLE_ALLOW_WORD_LEN)?;
        }

        // Authorship history.
        if p.authorship_history.len() > MAX_AUTHORSHIP_EVENTS {
            return Err(ValidationError::FieldTooLong {
                field: "authorship_history".to_string(),
                actual: p.authorship_history.len(),
                max: MAX_AUTHORSHIP_EVENTS,
            });
        }
        for ev in &p.authorship_history {
            if let Some(h) = &ev.handle {
                check_field_len("authorship_event.handle", h, MAX_AUTHOR_HANDLE_LEN)?;
            }
        }

        Ok(())
    }
}

fn check_field_len(field: &str, s: &str, max: usize) -> Result<(), ValidationError> {
    if s.chars().count() > max {
        return Err(ValidationError::FieldTooLong {
            field: field.to_string(),
            actual: s.chars().count(),
            max,
        });
    }
    Ok(())
}

fn is_zero_u32(v: &u32) -> bool {
    *v == 0
}

impl SnipAction {
    /// Plain skip (hard cut).
    pub const SKIP: SnipAction = SnipAction::Skip { xfade_audio: false, fade_ms: 0 };
}

fn validate_action(snip_id: &str, action: &SnipAction) -> Result<(), ValidationError> {
    match action {
        SnipAction::Skip { .. } | SnipAction::Silence | SnipAction::FreezeFrame => Ok(()),
        SnipAction::AudioReplace {
            offset_ms,
            crossfade_ms,
            ..
        } => {
            if *crossfade_ms > MAX_AUDIO_REPLACE_CROSSFADE_MS {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "crossfade_ms={crossfade_ms} > max {MAX_AUDIO_REPLACE_CROSSFADE_MS}"
                    ),
                });
            }
            if *offset_ms < MIN_AUDIO_REPLACE_OFFSET_MS
                || *offset_ms > MAX_AUDIO_REPLACE_OFFSET_MS
            {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "offset_ms={offset_ms} outside [{MIN_AUDIO_REPLACE_OFFSET_MS}, {MAX_AUDIO_REPLACE_OFFSET_MS}]"
                    ),
                });
            }
            Ok(())
        }
        SnipAction::MuteDialogue { mode, intensity } => {
            if !MUTE_DIALOGUE_MODES.iter().any(|m| m == mode) {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "mute_dialogue mode '{mode}' not in {MUTE_DIALOGUE_MODES:?}"
                    ),
                });
            }
            if *intensity > 100 {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "mute_dialogue intensity={intensity} > 100"
                    ),
                });
            }
            Ok(())
        }
        SnipAction::AudioBlur { mode, intensity } => {
            if !AUDIO_BLUR_MODES.iter().any(|m| m == mode) {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "audio_blur mode '{mode}' not in {AUDIO_BLUR_MODES:?}"
                    ),
                });
            }
            if *intensity > 100 {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "audio_blur intensity={intensity} > 100"
                    ),
                });
            }
            Ok(())
        }
        SnipAction::Beep {
            freq_hz,
            level_db,
        } => {
            if *freq_hz < MIN_BEEP_FREQ_HZ || *freq_hz > MAX_BEEP_FREQ_HZ {
                return Err(ValidationError::BeepOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "freq_hz={freq_hz} outside [{MIN_BEEP_FREQ_HZ}, {MAX_BEEP_FREQ_HZ}]"
                    ),
                });
            }
            if *level_db < MIN_BEEP_LEVEL_DB || *level_db > MAX_BEEP_LEVEL_DB {
                return Err(ValidationError::BeepOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "level_db={level_db} outside [{MIN_BEEP_LEVEL_DB}, {MAX_BEEP_LEVEL_DB}]"
                    ),
                });
            }
            Ok(())
        }
        SnipAction::CropVideo {
            x_pct,
            y_pct,
            w_pct,
            h_pct,
        } => {
            if !(0.0..1.0).contains(x_pct) || !(0.0..1.0).contains(y_pct) {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "crop_video origin out of range: x={x_pct}, y={y_pct}"
                    ),
                });
            }
            if !(0.0..=1.0).contains(w_pct) || !(0.0..=1.0).contains(h_pct) {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "crop_video size out of range: w={w_pct}, h={h_pct}"
                    ),
                });
            }
            if *x_pct + *w_pct > 1.0001 || *y_pct + *h_pct > 1.0001 {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "crop_video rect overflows frame: x+w={}, y+h={}",
                        x_pct + w_pct,
                        y_pct + h_pct
                    ),
                });
            }
            if w_pct * h_pct < 0.01 {
                return Err(ValidationError::AudioReplaceOutOfRange {
                    snip_id: snip_id.to_string(),
                    reason: format!(
                        "crop_video rect too small: area={} (min 0.01)",
                        w_pct * h_pct
                    ),
                });
            }
            Ok(())
        }
    }
}

fn validate_imdb_url(url: &str) -> Result<(), ValidationError> {
    // The real security concern is non-http schemes (javascript:, data:,
    // file:) being smuggled in. http:// vs https:// is just a transport
    // issue; we accept both so existing profiles with http URLs round-trip.
    // We also require the host to be *.imdb.com or imdb.com so a hostile
    // profile can't redirect the user to attacker.example through what
    // claims to be "the IMDb parental guide for this movie."
    let after_scheme = if let Some(rest) = url.strip_prefix("https://") {
        rest
    } else if let Some(rest) = url.strip_prefix("http://") {
        rest
    } else {
        return Err(ValidationError::BadImdbUrl {
            url: url.to_string(),
        });
    };
    // The authority ends at the first `/ ? # \` — browsers treat `\` like
    // `/`, so `https://evil.com\.imdb.com/` and `https://evil.com#.imdb.com/`
    // both go to evil.com and must not be read as imdb.com hosts.
    let authority_end = after_scheme
        .find(['/', '?', '#', '\\'])
        .unwrap_or(after_scheme.len());
    let authority = &after_scheme[..authority_end];
    // Userinfo (`https://www.imdb.com@evil.com/`) is never legitimate here.
    if authority.contains('@') {
        return Err(ValidationError::BadImdbUrl {
            url: url.to_string(),
        });
    }
    // Strip an optional `:port` (digits only).
    let host = match authority.rsplit_once(':') {
        Some((h, port)) if port.chars().all(|c| c.is_ascii_digit()) => h,
        Some(_) => {
            return Err(ValidationError::BadImdbUrl {
                url: url.to_string(),
            })
        }
        None => authority,
    };
    let host_lower = host.to_ascii_lowercase();
    let is_imdb = host_lower == "imdb.com" || host_lower.ends_with(".imdb.com");
    if !is_imdb {
        return Err(ValidationError::BadImdbUrl {
            url: url.to_string(),
        });
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct SnipGroup {
    pub id: String,
    pub name: String,
}

impl FreeFile {
    /// Build a new unsigned `.free` for the given file fingerprint and metadata.
    pub fn new(fingerprint: Fingerprint, name: impl Into<String>) -> Self {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(0);
        Self {
            schema: SCHEMA_VERSION,
            signature: None,
            pubkey: None,
            uploader: None,
            payload: Payload {
                fingerprint,
                metadata: ProfileMetadata {
                    name: name.into(),
                    movie_title: None,
                    movie_year: None,
                    version: 1,
                    notes: None,
                    created: now,
                    modified: now,
                    imdb_url: None,
                    aspect_ratio: None,
                    maps_filtered: None,
                    maps_unfiltered: None,
                    movie_director: None,
                    movie_stars: Vec::new(),
                    movie_plot: None,
                    imdb_rating: None,
                    imdb_id: None,
                    agenda_notice: None,
                    author: None,
                },
                snips: Vec::new(),
                groups: Vec::new(),
                markers: Vec::new(),
                flags: Vec::new(),
                work_stop_ms: None,
                completed_at: None,
                authorship_history: Vec::new(),
                subtitle_allows: Vec::new(),
                source: None,
            },
        }
    }

    pub fn add_snip(&mut self, snip: Snip) {
        self.payload.snips.push(snip);
        self.touch_modified();
    }

    fn touch_modified(&mut self) {
        self.payload.metadata.modified = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_secs())
            .unwrap_or(self.payload.metadata.modified);
    }
}

impl Snip {
    /// Build a snip with a fresh UUID v4 ID.
    pub fn new(
        start_ms: u64,
        end_ms: u64,
        categories: Vec<String>,
        action: SnipAction,
    ) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            start_ms,
            end_ms,
            categories,
            action,
            group_id: None,
            note: None,
        }
    }
}

impl SnipGroup {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            id: uuid::Uuid::new_v4().to_string(),
            name: name.into(),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample_fingerprint() -> Fingerprint {
        Fingerprint {
            filename: "movie.mkv".into(),
            size_bytes: 42_000_000,
            container: "matroska".into(),
            codec: "hevc".into(),
            duration_ms: 7_320_000,
            phash_samples: vec![],
        }
    }

    #[test]
    fn roundtrips_through_json() {
        let mut file = FreeFile::new(sample_fingerprint(), "Family Friendly");
        file.add_snip(Snip::new(
            60_000,
            68_000,
            vec!["language".into()],
            SnipAction::SKIP,
        ));
        file.add_snip(Snip::new(
            300_000,
            330_000,
            vec!["agenda:atheism".into()],
            SnipAction::Silence,
        ));
        file.add_snip(Snip::new(
            900_000,
            905_000,
            vec!["sex".into()],
            SnipAction::AudioReplace {
                from_before: true,
                offset_ms: 0,
                crossfade_ms: 1500,
            },
        ));

        let json = serde_json::to_string_pretty(&file).expect("serialize");
        let parsed: FreeFile = serde_json::from_str(&json).expect("deserialize");
        assert_eq!(file, parsed);
    }

    #[test]
    fn new_snip_has_fresh_id() {
        let a = Snip::new(0, 100, vec![], SnipAction::SKIP);
        let b = Snip::new(0, 100, vec![], SnipAction::SKIP);
        assert_ne!(a.id, b.id);
        assert_eq!(a.id.len(), 36); // UUID v4
    }

    #[test]
    fn subtitle_allows_round_trip_and_are_omitted_when_empty() {
        let mut file = FreeFile::new(sample_fingerprint(), "Allows");
        assert!(!serde_json::to_string(&file).unwrap().contains("subtitle_allows"));
        file.payload.subtitle_allows.push(SubtitleAllow { ms: 61_250, word: "god".into() });
        assert!(file.validate().is_ok());
        let back: FreeFile = serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(back.payload.subtitle_allows, file.payload.subtitle_allows);
        file.payload.subtitle_allows[0].word = "x".repeat(MAX_SUBTITLE_ALLOW_WORD_LEN + 1);
        assert!(file.validate().is_err());
    }

    #[test]
    fn skip_without_options_roundtrips_byte_identically() {
        // Old profiles (and the TV gateway) write a bare skip. It must parse
        // and re-serialize to the exact same bytes, or existing Ed25519
        // signatures (over serde_json::to_vec(payload)) would break.
        let old = r#"{"type":"skip"}"#;
        let parsed: SnipAction = serde_json::from_str(old).unwrap();
        assert_eq!(parsed, SnipAction::SKIP);
        assert_eq!(serde_json::to_vec(&parsed).unwrap(), old.as_bytes());

        // Explicit defaults are accepted and normalized away.
        let parsed: SnipAction =
            serde_json::from_str(r#"{"type":"skip","xfade_audio":false,"fade_ms":0}"#).unwrap();
        assert_eq!(serde_json::to_string(&parsed).unwrap(), old);

        // Each option survives a round trip.
        let x = SnipAction::Skip { xfade_audio: true, fade_ms: 0 };
        assert_eq!(serde_json::to_string(&x).unwrap(), r#"{"type":"skip","xfade_audio":true}"#);
        let f = SnipAction::Skip { xfade_audio: false, fade_ms: 600 };
        assert_eq!(serde_json::to_string(&f).unwrap(), r#"{"type":"skip","fade_ms":600}"#);
    }

    #[test]
    fn action_serializes_with_type_tag() {
        let json = serde_json::to_string(&SnipAction::SKIP).unwrap();
        assert_eq!(json, r#"{"type":"skip"}"#);

        let json = serde_json::to_string(&SnipAction::AudioReplace {
            from_before: false,
            offset_ms: 0,
            crossfade_ms: 1500,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"audio_replace","from_before":false,"offset_ms":0,"crossfade_ms":1500}"#
        );
    }

    #[test]
    fn beep_serializes_with_type_tag_and_fields() {
        let json = serde_json::to_string(&SnipAction::Beep {
            freq_hz: 1000,
            level_db: -22,
        })
        .unwrap();
        assert_eq!(
            json,
            r#"{"type":"beep","freq_hz":1000,"level_db":-22}"#
        );
    }

    #[test]
    fn validate_rejects_inverted_snip_range() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        file.add_snip(Snip::new(1000, 500, vec![], SnipAction::SKIP));
        let err = file.validate().unwrap_err();
        assert!(matches!(err, ValidationError::InvalidSnipRange { .. }));
    }

    #[test]
    fn validate_rejects_oversized_note() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        let big = "x".repeat(MAX_SNIP_NOTE_LEN + 1);
        let mut snip = Snip::new(100, 200, vec![], SnipAction::SKIP);
        snip.note = Some(big);
        file.add_snip(snip);
        let err = file.validate().unwrap_err();
        assert!(matches!(err, ValidationError::FieldTooLong { .. }));
    }

    #[test]
    fn validate_rejects_beep_out_of_range() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        file.add_snip(Snip::new(
            100,
            200,
            vec![],
            SnipAction::Beep { freq_hz: 99_999, level_db: 0 },
        ));
        let err = file.validate().unwrap_err();
        assert!(matches!(err, ValidationError::BeepOutOfRange { .. }));
    }

    #[test]
    fn validate_rejects_javascript_imdb_url() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        file.payload.metadata.imdb_url =
            Some("javascript:alert('pwn')//imdb.com".to_string());
        let err = file.validate().unwrap_err();
        assert!(matches!(err, ValidationError::BadImdbUrl { .. }));
    }

    #[test]
    fn validate_rejects_off_domain_url() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        file.payload.metadata.imdb_url =
            Some("https://attacker.example/imdb.com/fake".to_string());
        let err = file.validate().unwrap_err();
        assert!(matches!(err, ValidationError::BadImdbUrl { .. }));
    }

    #[test]
    fn validate_accepts_http_and_https_imdb_subdomains() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        for url in [
            "https://www.imdb.com/title/tt0117500/parentalguide/",
            "http://imdb.com/title/x",
            "https://m.imdb.com/title/x",
            "https://pro.imdb.com/title/x",
            "https://www.imdb.com/title/tt0111161/parentalguide",
            "https://www.imdb.com",
            "https://www.imdb.com:443/title/x",
            "https://www.imdb.com?ref=x",
            "https://www.imdb.com#top",
        ] {
            file.payload.metadata.imdb_url = Some(url.to_string());
            assert!(file.validate().is_ok(), "should accept {url}");
        }
    }

    #[test]
    fn validate_rejects_imdb_host_spoofs() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        for url in [
            "https://evil.com#.imdb.com/",
            "https://evil.com\\.imdb.com/",
            "https://evil.com?.imdb.com/",
            "https://www.imdb.com@evil.com/",
            "https://user@www.imdb.com/title/x",
            "https://evil.com:.imdb.com/",
            "https://evil.com/.imdb.com",
            "https://imdb.com.evil.com/",
            "https://notimdb.com/",
        ] {
            file.payload.metadata.imdb_url = Some(url.to_string());
            let err = file.validate().unwrap_err();
            assert!(
                matches!(err, ValidationError::BadImdbUrl { .. }),
                "should reject {url}"
            );
        }
    }

    #[test]
    fn validate_rejects_too_many_snips() {
        let mut file = FreeFile::new(sample_fingerprint(), "Test");
        for i in 0..MAX_SNIPS_PER_PROFILE + 1 {
            file.payload.snips.push(Snip::new(
                i as u64 * 10,
                i as u64 * 10 + 5,
                vec![],
                SnipAction::SKIP,
            ));
        }
        let err = file.validate().unwrap_err();
        assert!(matches!(err, ValidationError::TooManySnips { .. }));
    }

    #[test]
    fn validate_accepts_well_formed_profile() {
        let mut file = FreeFile::new(sample_fingerprint(), "Family Friendly");
        file.add_snip(Snip::new(
            10_000,
            12_000,
            vec!["language".into()],
            SnipAction::SKIP,
        ));
        file.add_snip(Snip::new(
            30_000,
            32_000,
            vec!["sex".into()],
            SnipAction::Beep { freq_hz: 1000, level_db: -22 },
        ));
        file.payload.metadata.imdb_url =
            Some("https://www.imdb.com/title/tt0117500/parentalguide/".to_string());
        assert!(file.validate().is_ok());
    }

    #[test]
    fn agenda_notice_round_trips_and_is_omitted_when_unset() {
        let mut file = FreeFile::new(sample_fingerprint(), "Agenda");
        let json = serde_json::to_string(&file).unwrap();
        assert!(!json.contains("agenda_notice"));
        file.payload.metadata.agenda_notice = Some(AgendaNotice {
            text: "This film argues that...".into(),
            author: Some("A. Philosopher".into()),
            music_start_ms: Some(5_400_000),
        });
        assert!(file.validate().is_ok());
        let back: FreeFile = serde_json::from_str(&serde_json::to_string(&file).unwrap()).unwrap();
        assert_eq!(back.payload.metadata.agenda_notice, file.payload.metadata.agenda_notice);
        file.payload.metadata.agenda_notice.as_mut().unwrap().text = "x".repeat(MAX_AGENDA_NOTICE_LEN + 1);
        assert!(file.validate().is_err());
    }

    #[test]
    fn beep_deserializes_with_defaults_when_fields_missing() {
        // A `.free` file written by a future / lossy producer that only
        // emits the type tag should still load with sensible defaults.
        let json = r#"{"type":"beep"}"#;
        let action: SnipAction = serde_json::from_str(json).unwrap();
        match action {
            SnipAction::Beep { freq_hz, level_db } => {
                assert_eq!(freq_hz, 1000);
                assert_eq!(level_db, default_beep_level_db());
            }
            _ => panic!("expected Beep"),
        }
    }

    #[test]
    fn audio_replace_deserializes_old_files_without_new_fields() {
        // Profiles saved before offset_ms / crossfade_ms existed must still
        // load — serde(default) supplies sensible defaults.
        let json = r#"{"type":"audio_replace","from_before":true}"#;
        let action: SnipAction = serde_json::from_str(json).unwrap();
        match action {
            SnipAction::AudioReplace { from_before, offset_ms, crossfade_ms } => {
                assert_eq!(from_before, true);
                assert_eq!(offset_ms, 0);
                assert_eq!(crossfade_ms, 1500);
            }
            _ => panic!("expected AudioReplace"),
        }
    }

    #[test]
    fn author_and_source_omitted_when_none() {
        let f = FreeFile::new(sample_fingerprint(), "X");
        let json = serde_json::to_string(&f).unwrap();
        assert!(!json.contains("\"author\""));
        assert!(!json.contains("\"source\""));
        // Older files without them load with None.
        let back: FreeFile = serde_json::from_str(&json).unwrap();
        assert_eq!(back.payload.metadata.author, None);
        assert_eq!(back.payload.source, None);
    }

    #[test]
    fn author_and_source_round_trip() {
        let mut f = FreeFile::new(sample_fingerprint(), "X");
        f.payload.metadata.author = Some("snippy_the_happy_snipper".into());
        f.payload.source = Some(SourceDetails {
            width: Some(1920),
            height: Some(800),
            duration_ms: Some(7_201_234),
            bitrate_bps: Some(8_500_000),
            container: Some("matroska".into()),
            video_codec: Some("hevc".into()),
            audio_codecs: vec!["eac3".into(), "aac".into()],
            fps: Some(23.976),
        });
        f.validate().unwrap();
        let back: FreeFile = serde_json::from_str(&serde_json::to_string(&f).unwrap()).unwrap();
        assert_eq!(back, f);
        // Partial source: empty parts are left out of the JSON.
        f.payload.source = Some(SourceDetails { width: Some(640), ..Default::default() });
        let json = serde_json::to_string(&f.payload.source).unwrap();
        assert_eq!(json, "{\"width\":640}");
    }

    #[test]
    fn author_and_source_validation() {
        let mut f = FreeFile::new(sample_fingerprint(), "X");
        f.payload.metadata.author = Some("a".repeat(MAX_AUTHOR_HANDLE_LEN));
        assert!(f.validate().is_ok());
        f.payload.metadata.author = Some("a".repeat(MAX_AUTHOR_HANDLE_LEN + 1));
        assert!(matches!(f.validate(), Err(ValidationError::FieldTooLong { .. })));
        f.payload.metadata.author = Some("bad
name".into());
        assert!(matches!(f.validate(), Err(ValidationError::InvalidValue { .. })));
        f.payload.metadata.author = None;

        f.payload.source = Some(SourceDetails { fps: Some(f64::INFINITY), ..Default::default() });
        assert!(f.validate().is_err());
        f.payload.source = Some(SourceDetails { fps: Some(-1.0), ..Default::default() });
        assert!(f.validate().is_err());
        f.payload.source = Some(SourceDetails { width: Some(200_000), ..Default::default() });
        assert!(f.validate().is_err());
        f.payload.source = Some(SourceDetails { container: Some("x".repeat(MAX_SOURCE_FIELD_LEN + 1)), ..Default::default() });
        assert!(f.validate().is_err());
        f.payload.source = Some(SourceDetails { audio_codecs: vec!["aac".into(); MAX_SOURCE_AUDIO_CODECS + 1], ..Default::default() });
        assert!(f.validate().is_err());
        f.payload.source = Some(SourceDetails { fps: Some(29.97), audio_codecs: vec!["aac".into()], ..Default::default() });
        assert!(f.validate().is_ok());
    }
}
