//! "Find profiles for this file": score a video's fingerprint (sent by the
//! desktop app) against the fingerprints stored with Hub profiles.
//!
//! The database pre-filters by duration (±3 %, at least ±2 s); the actual
//! decision is fvp-core's `score_against`, the same scoring the app uses for
//! `.free` files in a video's folder, so the Hub and the app always agree.
//!
//! Stored fingerprints have no file name or size (stripped at upload), and the
//! app doesn't send them either: matching is on content only (duration,
//! container, codec, pHash samples). The scoring wrapper makes sure the empty
//! name / zero size on both sides can never count as "same file".

use fvp_core::fingerprint::{score_against, MatchQuality};
use fvp_core::profile::{Fingerprint, PhashSample};
use serde::{Deserialize, Serialize};

use crate::error::ApiError;
use crate::profiles::{clean_text, MAX_PHASH_HASH_LEN, MAX_PHASH_SAMPLES};

/// At most this many results.
pub const MAX_RESULTS: usize = 20;
/// At most this many candidates come back from the duration pre-filter.
pub const MAX_CANDIDATES: i64 = 2000;
/// Longest video we accept a fingerprint for (48 hours).
pub const MAX_DURATION_MS: u64 = 48 * 60 * 60 * 1000;
const MAX_FIELD_CHARS: usize = 64;

#[derive(Debug, Deserialize)]
pub struct MatchReq {
    pub duration_ms: u64,
    #[serde(default)]
    pub container: String,
    #[serde(default)]
    pub codec: String,
    #[serde(default)]
    pub phash_samples: Vec<PhashSample>,
}

/// What the API reports.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HubQuality {
    Close,
    Exact,
}

impl HubQuality {
    pub fn as_str(self) -> &'static str {
        match self {
            HubQuality::Exact => "exact",
            HubQuality::Close => "close",
        }
    }
}

fn bad(message: &str) -> ApiError {
    ApiError::bad_request("invalid_fingerprint", message.to_string())
}

/// Check and tidy the request.
pub fn validate(mut req: MatchReq) -> Result<MatchReq, ApiError> {
    if req.duration_ms == 0 || req.duration_ms > MAX_DURATION_MS {
        return Err(bad("The video's length is missing or not plausible."));
    }
    req.container = clean_text(&req.container);
    req.codec = clean_text(&req.codec);
    if req.container.chars().count() > MAX_FIELD_CHARS || req.codec.chars().count() > MAX_FIELD_CHARS {
        return Err(bad("The video's container or codec name is too long."));
    }
    if req.phash_samples.len() > MAX_PHASH_SAMPLES
        || req.phash_samples.iter().any(|s| s.hash.len() > MAX_PHASH_HASH_LEN || !s.position.is_finite())
    {
        return Err(bad("The video's fingerprint has an unexpected shape."));
    }
    Ok(req)
}

/// SQL pre-filter: durations within ±3 % (and at least the scorer's ±2 s).
pub fn duration_window(duration_ms: u64) -> (i64, i64) {
    let d = duration_ms.min(MAX_DURATION_MS) as i64;
    let slack = (d * 3 / 100).max(2_000);
    ((d - slack).max(0), d + slack)
}

/// One stored profile's fingerprint essentials (from the `profiles` row).
#[derive(Debug, Clone)]
pub struct Stored {
    pub id: i64,
    pub duration_ms: i64,
    pub container: String,
    pub codec: String,
    pub phash_samples: serde_json::Value,
}

/// Content-only score of a stored fingerprint against the app's. `None` when
/// it isn't at least a close match ("weak" = only the length agrees, which
/// happens between unrelated films too, so it isn't offered).
pub fn quality(stored: &Stored, video: &MatchReq) -> Option<HubQuality> {
    let samples: Vec<PhashSample> = serde_json::from_value(stored.phash_samples.clone()).unwrap_or_default();
    // Different, non-empty names and sizes: stored copies have "" / 0, and
    // matching must never treat "both unknown" as "same file".
    let profile_fp = Fingerprint {
        filename: "\u{1}stored".into(),
        size_bytes: 1,
        container: stored.container.clone(),
        codec: stored.codec.clone(),
        duration_ms: stored.duration_ms.max(0) as u64,
        phash_samples: samples,
    };
    let video_fp = Fingerprint {
        filename: "\u{1}query".into(),
        size_bytes: 2,
        container: video.container.clone(),
        codec: video.codec.clone(),
        duration_ms: video.duration_ms,
        phash_samples: video.phash_samples.clone(),
    };
    match score_against(&profile_fp, &video_fp).quality {
        MatchQuality::Exact => Some(HubQuality::Exact),
        MatchQuality::Soft => Some(HubQuality::Close),
        MatchQuality::Weak | MatchQuality::NoMatch => None,
    }
}

/// Score every candidate; keep the matches, best first (ties keep the
/// candidates' order). Ids only; the caller loads the cards.
pub fn rank(candidates: &[Stored], video: &MatchReq) -> Vec<(i64, HubQuality)> {
    let mut out: Vec<(i64, HubQuality)> =
        candidates.iter().filter_map(|c| quality(c, video).map(|q| (c.id, q))).collect();
    out.sort_by(|a, b| b.1.cmp(&a.1));
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn req(dur: u64, container: &str, codec: &str, hashes: &[(f64, &str)]) -> MatchReq {
        MatchReq {
            duration_ms: dur,
            container: container.into(),
            codec: codec.into(),
            phash_samples: hashes.iter().map(|(p, h)| PhashSample { position: *p, hash: (*h).into() }).collect(),
        }
    }

    fn stored(id: i64, dur: i64, container: &str, codec: &str, hashes: &[(f64, &str)]) -> Stored {
        Stored {
            id,
            duration_ms: dur,
            container: container.into(),
            codec: codec.into(),
            phash_samples: json!(hashes.iter().map(|(p, h)| json!({ "position": p, "hash": h })).collect::<Vec<_>>()),
        }
    }

    const H1: &str = "00ff00ff00ff00ff";
    const H1_NEAR: &str = "00ff00ff00ff00fe"; // 1 bit off
    const H_FAR: &str = "ff00ff00ff00ff00"; // 64 bits off

    #[test]
    fn window() {
        assert_eq!(duration_window(7_200_000), (6_984_000, 7_416_000));
        // short videos: at least ±2 s
        assert_eq!(duration_window(10_000), (8_000, 12_000));
        assert_eq!(duration_window(1_000), (0, 3_000));
    }

    #[test]
    fn same_pictures_is_exact_even_after_reencode() {
        let v = req(7_200_000, "matroska", "hevc", &[(0.05, H1), (0.5, H1)]);
        let s = stored(1, 7_201_000, "mov,mp4,m4a,3gp,3g2,mj2", "h264", &[(0.05, H1_NEAR), (0.5, H1)]);
        assert_eq!(quality(&s, &v), Some(HubQuality::Exact));
    }

    #[test]
    fn empty_name_and_size_never_make_it_exact() {
        // No pHash on either side, same container/codec/length: only "close".
        let v = req(7_200_000, "matroska", "hevc", &[]);
        let s = stored(1, 7_200_000, "matroska", "hevc", &[]);
        assert_eq!(quality(&s, &v), Some(HubQuality::Close));
    }

    #[test]
    fn length_only_or_different_pictures_is_not_offered() {
        let v = req(7_200_000, "matroska", "hevc", &[(0.5, H1)]);
        assert_eq!(quality(&stored(1, 7_200_500, "avi", "mpeg4", &[]), &v), None);
        assert_eq!(quality(&stored(2, 7_200_500, "avi", "mpeg4", &[(0.5, H_FAR)]), &v), None);
        // Outside the scorer's ±2 s, even with the same container.
        assert_eq!(quality(&stored(3, 7_210_000, "matroska", "hevc", &[(0.5, H1)]), &v), None);
    }

    #[test]
    fn ranking_puts_exact_first_and_drops_non_matches() {
        let v = req(7_200_000, "matroska", "hevc", &[(0.5, H1)]);
        let cands = vec![
            stored(10, 7_200_000, "matroska", "h264", &[]),     // close (container)
            stored(11, 7_200_000, "avi", "mpeg4", &[]),         // weak: dropped
            stored(12, 7_199_000, "avi", "mpeg4", &[(0.5, H1)]), // exact (pHash)
            stored(13, 7_200_000, "matroska", "hevc", &[]),     // close
        ];
        assert_eq!(rank(&cands, &v), vec![(12, HubQuality::Exact), (10, HubQuality::Close), (13, HubQuality::Close)]);
    }

    #[test]
    fn junk_samples_in_the_database_are_ignored() {
        let v = req(7_200_000, "matroska", "hevc", &[]);
        let mut s = stored(1, 7_200_000, "matroska", "x", &[]);
        s.phash_samples = json!("not a list");
        assert_eq!(quality(&s, &v), Some(HubQuality::Close));
    }

    #[test]
    fn validation() {
        assert_eq!(validate(req(0, "", "", &[])).unwrap_err().code, "invalid_fingerprint");
        assert!(validate(req(MAX_DURATION_MS + 1, "", "", &[])).is_err());
        assert!(validate(req(1000, &"x".repeat(65), "", &[])).is_err());
        let many: Vec<(f64, &str)> = (0..101).map(|i| (i as f64 / 101.0, H1)).collect();
        assert!(validate(req(1000, "", "", &many)).is_err());
        assert!(validate(req(1000, "", "", &[(0.1, &"a".repeat(65))])).is_err());
        let ok = validate(req(1000, "  matroska ", "hevc", &[(0.1, H1)])).unwrap();
        assert_eq!(ok.container, "matroska");
    }
}
