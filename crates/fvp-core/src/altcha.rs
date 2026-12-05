//! Solve the FVP Hub's proof-of-work captcha (ALTCHA, classic "v1" format)
//! without a browser.
//!
//! The Hub hands out `{ algorithm: "SHA-256", challenge, maxnumber, salt, signature }`
//! where `challenge = hex(SHA-256(salt || decimal(number)))` for a secret
//! `number <= maxnumber`. Solving means finding that number by brute force
//! (on average `maxnumber / 2` hashes, well under a second). The answer goes
//! back as `base64(JSON { algorithm, challenge, number, salt, signature, took })`,
//! exactly what the browser widget sends, so the Hub checks both the same way.
//!
//! The desktop app uses this for uploads; the Hub's tests use it to prove the
//! solver and the server's verifier agree.

use base64::Engine;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const ALGORITHM: &str = "SHA-256";
/// Refuse challenges that would take unreasonably long to solve (the Hub
/// uses 100 000).
pub const MAX_ACCEPTED_NUMBER: u64 = 10_000_000;

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Challenge {
    pub algorithm: String,
    pub challenge: String,
    pub maxnumber: u64,
    pub salt: String,
    pub signature: String,
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SolveError {
    #[error("unsupported captcha algorithm")]
    UnsupportedAlgorithm,
    #[error("captcha challenge is too large")]
    TooLarge,
    #[error("captcha challenge has no solution")]
    NoSolution,
}

fn hash_hex(salt: &str, number: u64) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(number.to_string().as_bytes());
    let digest = h.finalize();
    let mut s = String::with_capacity(64);
    for b in digest {
        s.push_str(&format!("{b:02x}"));
    }
    s
}

/// The secret number behind the challenge.
pub fn solve_number(c: &Challenge) -> Result<u64, SolveError> {
    if c.algorithm != ALGORITHM {
        return Err(SolveError::UnsupportedAlgorithm);
    }
    if c.maxnumber > MAX_ACCEPTED_NUMBER {
        return Err(SolveError::TooLarge);
    }
    let target = c.challenge.to_ascii_lowercase();
    (0..=c.maxnumber).find(|n| hash_hex(&c.salt, *n) == target).ok_or(SolveError::NoSolution)
}

/// The base64 payload to send as the `altcha` field.
pub fn solve(c: &Challenge) -> Result<String, SolveError> {
    let started = std::time::Instant::now();
    let number = solve_number(c)?;
    let json = serde_json::json!({
        "algorithm": c.algorithm,
        "challenge": c.challenge,
        "number": number,
        "salt": c.salt,
        "signature": c.signature,
        "took": started.elapsed().as_millis() as u64,
    });
    Ok(base64::engine::general_purpose::STANDARD.encode(json.to_string()))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn challenge_for(salt: &str, number: u64, maxnumber: u64) -> Challenge {
        Challenge {
            algorithm: ALGORITHM.into(),
            challenge: hash_hex(salt, number),
            maxnumber,
            salt: salt.into(),
            signature: "00".into(),
        }
    }

    #[test]
    fn known_vector() {
        // SHA-256("abc" || "123") = SHA-256("abc123")
        assert_eq!(hash_hex("abc", 123), "6ca13d52ca70c883e0f0bb101e425a89e8624de51db2d2392593af6a84118090");
    }

    #[test]
    fn solves_and_encodes() {
        let c = challenge_for("deadbeef?expires=100", 4321, 10_000);
        assert_eq!(solve_number(&c), Ok(4321));
        let raw = base64::engine::general_purpose::STANDARD.decode(solve(&c).unwrap()).unwrap();
        let v: serde_json::Value = serde_json::from_slice(&raw).unwrap();
        assert_eq!(v["number"], 4321);
        assert_eq!(v["salt"], "deadbeef?expires=100");
        assert_eq!(v["signature"], "00");
        assert_eq!(v["algorithm"], "SHA-256");
    }

    #[test]
    fn refuses_bad_challenges() {
        let mut c = challenge_for("s", 5, 10);
        c.algorithm = "SHA-1".into();
        assert_eq!(solve_number(&c), Err(SolveError::UnsupportedAlgorithm));
        let c = challenge_for("s", 50, 10); // number beyond maxnumber
        assert_eq!(solve_number(&c), Err(SolveError::NoSolution));
        let c = challenge_for("s", 5, MAX_ACCEPTED_NUMBER + 1);
        assert_eq!(solve_number(&c), Err(SolveError::TooLarge));
    }
}
