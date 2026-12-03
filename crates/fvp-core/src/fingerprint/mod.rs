pub mod phash;
pub mod scoring;

pub use scoring::{scan_folder, score_against, MatchQuality, MatchResult, MatchScore};
