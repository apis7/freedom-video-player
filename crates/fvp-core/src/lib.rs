//! Code shared by the Freedom Video Player desktop app and the FVP
//! website, so the two can never disagree about what a valid `.free`
//! profile is or how well a profile matches a video:
//!
//! - `profile` — the `.free` schema, post-parse validation, Ed25519
//!   signing / verification, and file I/O.
//! - `fingerprint` — match scoring between a video's fingerprint and a
//!   profile's, plus the perceptual-hash comparison helpers.
//! - `altcha` — solving the Hub's proof-of-work captcha (used by the app
//!   for uploads; the Hub's tests check it against the server's verifier).
//!
//! Deliberately free of Tauri, libmpv and image decoding.

pub mod altcha;
pub mod fingerprint;
pub mod profile;
