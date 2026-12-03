//! Code shared by the Freedom Video Player desktop app and the FVP
//! website, so the two can never disagree about what a valid `.free`
//! profile is or how well a profile matches a video:
//!
//! - `profile` — the `.free` schema, post-parse validation, Ed25519
//!   signing / verification, and file I/O.
//! - `fingerprint` — match scoring between a video's fingerprint and a
//!   profile's, plus the perceptual-hash comparison helpers.
//!
//! Deliberately free of Tauri, libmpv and image decoding.

pub mod fingerprint;
pub mod profile;
