//! Self-hosted ALTCHA proof-of-work captcha, classic ("v1") challenge format.
//!
//! Challenge: `{ algorithm: "SHA-256", challenge, maxnumber, salt, signature }` where
//!   salt      = "<random hex>?expires=<unix seconds>"
//!   challenge = hex(SHA-256(salt || decimal(number)))   for a secret random number
//!   signature = hex(HMAC-SHA-256(ALTCHA_HMAC_KEY, challenge))
//! The widget (npm `altcha` v3, which still speaks this format) brute-forces
//! `number` and returns base64(JSON{ algorithm, challenge, number, salt, signature, took }).
//!
//! Verification: algorithm, HMAC signature (constant time), hash, expiry from the
//! salt (which the signature covers via the challenge hash), then single use.

use std::collections::HashMap;
use std::sync::Mutex;

use base64::Engine;
use hmac::{Hmac, Mac};
use rand::{Rng, RngCore};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

type HmacSha256 = Hmac<Sha256>;

pub const ALGORITHM: &str = "SHA-256";
/// Challenges are valid for 10 minutes.
pub const TTL_SECS: u64 = 600;
/// Average work = MAX_NUMBER / 2 SHA-256 hashes: about 1-3 s in a desktop browser
/// (the widget spreads it over its Web Workers), longer on slow phones;
/// well under a second in the desktop app (native Rust; fvp-core accepts up to 10M).
pub const MAX_NUMBER: u64 = 1_000_000;
const MAX_PAYLOAD_LEN: usize = 2048;

#[derive(Debug, Serialize, Deserialize, PartialEq)]
pub struct Challenge {
    pub algorithm: String,
    pub challenge: String,
    pub maxnumber: u64,
    pub salt: String,
    pub signature: String,
}

#[derive(Debug, Deserialize)]
struct Payload {
    algorithm: String,
    challenge: String,
    number: u64,
    salt: String,
    signature: String,
}

#[derive(Debug, PartialEq, Eq)]
pub enum AltchaError {
    Malformed,
    WrongAlgorithm,
    BadSignature,
    WrongSolution,
    Expired,
    AlreadyUsed,
}

/// A solved, genuine, unexpired challenge (not yet checked for reuse).
#[derive(Debug, PartialEq, Eq)]
pub struct Verified {
    pub challenge: String,
    pub expires: u64,
}

pub struct Altcha {
    key: Vec<u8>,
    max_number: u64,
    ttl_secs: u64,
}

impl Altcha {
    pub fn new(key: Vec<u8>) -> Self {
        Altcha { key, max_number: MAX_NUMBER, ttl_secs: TTL_SECS }
    }

    #[cfg(test)]
    fn with_max_number(mut self, n: u64) -> Self {
        self.max_number = n;
        self
    }

    fn sign(&self, challenge: &str) -> HmacSha256 {
        let mut mac = HmacSha256::new_from_slice(&self.key).expect("HMAC accepts any key length");
        mac.update(challenge.as_bytes());
        mac
    }

    pub fn create(&self, now_unix: u64, rng: &mut impl RngCore) -> Challenge {
        let mut salt_bytes = [0u8; 12];
        rng.fill_bytes(&mut salt_bytes);
        let salt = format!("{}?expires={}", hex::encode(salt_bytes), now_unix + self.ttl_secs);
        let number = rng.gen_range(0..=self.max_number);
        let challenge = hash_hex(&salt, number);
        let signature = hex::encode(self.sign(&challenge).finalize().into_bytes());
        Challenge { algorithm: ALGORITHM.into(), challenge, maxnumber: self.max_number, salt, signature }
    }

    pub fn verify(&self, payload_b64: &str, now_unix: u64) -> Result<Verified, AltchaError> {
        let payload_b64 = payload_b64.trim();
        if payload_b64.is_empty() || payload_b64.len() > MAX_PAYLOAD_LEN {
            return Err(AltchaError::Malformed);
        }
        let raw = base64::engine::general_purpose::STANDARD
            .decode(payload_b64)
            .or_else(|_| base64::engine::general_purpose::URL_SAFE_NO_PAD.decode(payload_b64))
            .map_err(|_| AltchaError::Malformed)?;
        let p: Payload = serde_json::from_slice(&raw).map_err(|_| AltchaError::Malformed)?;

        if p.algorithm != ALGORITHM {
            return Err(AltchaError::WrongAlgorithm);
        }
        let sig = hex::decode(&p.signature).map_err(|_| AltchaError::BadSignature)?;
        self.sign(&p.challenge).verify_slice(&sig).map_err(|_| AltchaError::BadSignature)?;

        if p.number > self.max_number || hash_hex(&p.salt, p.number) != p.challenge.to_ascii_lowercase() {
            return Err(AltchaError::WrongSolution);
        }

        let expires = salt_expires(&p.salt).ok_or(AltchaError::Malformed)?;
        if now_unix > expires || expires > now_unix + self.ttl_secs + 60 {
            return Err(AltchaError::Expired);
        }
        Ok(Verified { challenge: p.challenge.to_ascii_lowercase(), expires })
    }
}

fn hash_hex(salt: &str, number: u64) -> String {
    let mut h = Sha256::new();
    h.update(salt.as_bytes());
    h.update(number.to_string().as_bytes());
    hex::encode(h.finalize())
}

fn salt_expires(salt: &str) -> Option<u64> {
    let (_, query) = salt.split_once('?')?;
    query.split('&').find_map(|kv| kv.strip_prefix("expires=")).and_then(|v| v.parse().ok())
}

/// Single-use guard: challenges already spent, kept in memory until they expire.
/// (A restart forgets it; a challenge used before a restart could be replayed
/// once within its remaining <=10 minutes. Acceptable for a sign-up captcha.)
pub struct UsedChallenges {
    inner: Mutex<HashMap<String, u64>>,
    cap: usize,
}

impl UsedChallenges {
    pub fn new(cap: usize) -> Self {
        UsedChallenges { inner: Mutex::new(HashMap::new()), cap }
    }

    /// Marks the challenge used. `Err(AlreadyUsed)` if it was spent before
    /// (or, fail-closed, if the set is full of unexpired entries).
    pub fn spend(&self, v: &Verified, now_unix: u64) -> Result<(), AltchaError> {
        let mut m = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        if m.contains_key(&v.challenge) {
            return Err(AltchaError::AlreadyUsed);
        }
        if m.len() >= self.cap {
            m.retain(|_, exp| *exp >= now_unix);
            if m.len() >= self.cap {
                return Err(AltchaError::AlreadyUsed);
            }
        }
        m.insert(v.challenge.clone(), v.expires);
        Ok(())
    }

    pub fn prune(&self, now_unix: u64) {
        let mut m = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        m.retain(|_, exp| *exp >= now_unix);
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.inner.lock().unwrap().len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand::rngs::StdRng;
    use rand::SeedableRng;

    const KEY: &[u8] = b"test-key-test-key-test-key-test-key!";

    /// What the browser widget does.
    fn solve(c: &Challenge) -> String {
        let n = (0..=c.maxnumber).find(|n| hash_hex(&c.salt, *n) == c.challenge).expect("solvable");
        let json = serde_json::json!({
            "algorithm": c.algorithm, "challenge": c.challenge, "number": n,
            "salt": c.salt, "signature": c.signature, "took": 42
        });
        base64::engine::general_purpose::STANDARD.encode(json.to_string())
    }

    fn setup() -> (Altcha, Challenge) {
        let a = Altcha::new(KEY.to_vec()).with_max_number(2_000);
        let c = a.create(1_000_000, &mut StdRng::seed_from_u64(7));
        (a, c)
    }

    #[test]
    fn roundtrip_and_expiry_in_salt() {
        let (a, c) = setup();
        assert_eq!(c.algorithm, "SHA-256");
        assert!(c.salt.ends_with("?expires=1000600"));
        let v = a.verify(&solve(&c), 1_000_010).unwrap();
        assert_eq!(v.expires, 1_000_600);
    }

    #[test]
    fn expired_refused() {
        let (a, c) = setup();
        assert_eq!(a.verify(&solve(&c), 1_000_601), Err(AltchaError::Expired));
    }

    #[test]
    fn other_key_refused() {
        let (_, c) = setup();
        let other = Altcha::new(b"another-key-another-key-another-key".to_vec()).with_max_number(2_000);
        assert_eq!(other.verify(&solve(&c), 1_000_010), Err(AltchaError::BadSignature));
    }

    #[test]
    fn wrong_number_refused() {
        let (a, c) = setup();
        let n = (0..=c.maxnumber).find(|n| hash_hex(&c.salt, *n) == c.challenge).unwrap();
        let json = serde_json::json!({
            "algorithm": c.algorithm, "challenge": c.challenge, "number": n + 1,
            "salt": c.salt, "signature": c.signature
        });
        let p = base64::engine::general_purpose::STANDARD.encode(json.to_string());
        assert_eq!(a.verify(&p, 1_000_010), Err(AltchaError::WrongSolution));
    }

    #[test]
    fn tampered_expiry_refused() {
        let (a, c) = setup();
        // Pushing the expiry out changes the salt, so the hash no longer matches the signed challenge.
        let n = (0..=c.maxnumber).find(|n| hash_hex(&c.salt, *n) == c.challenge).unwrap();
        let json = serde_json::json!({
            "algorithm": c.algorithm, "challenge": c.challenge, "number": n,
            "salt": c.salt.replace("1000600", "9999999"), "signature": c.signature
        });
        let p = base64::engine::general_purpose::STANDARD.encode(json.to_string());
        assert_eq!(a.verify(&p, 1_000_010), Err(AltchaError::WrongSolution));
    }

    #[test]
    fn garbage_refused() {
        let (a, _) = setup();
        assert_eq!(a.verify("", 0), Err(AltchaError::Malformed));
        assert_eq!(a.verify("not base64 !!", 0), Err(AltchaError::Malformed));
        let p = base64::engine::general_purpose::STANDARD.encode("{\"x\":1}");
        assert_eq!(a.verify(&p, 0), Err(AltchaError::Malformed));
        let json = serde_json::json!({
            "algorithm": "SHA-1", "challenge": "aa", "number": 1, "salt": "x", "signature": "00"
        });
        let p = base64::engine::general_purpose::STANDARD.encode(json.to_string());
        assert_eq!(a.verify(&p, 0), Err(AltchaError::WrongAlgorithm));
    }

    #[test]
    fn single_use() {
        let (a, c) = setup();
        let used = UsedChallenges::new(10);
        let p = solve(&c);
        let v = a.verify(&p, 1_000_010).unwrap();
        assert!(used.spend(&v, 1_000_010).is_ok());
        let v2 = a.verify(&p, 1_000_020).unwrap();
        assert_eq!(used.spend(&v2, 1_000_020), Err(AltchaError::AlreadyUsed));
        used.prune(1_000_601);
        assert_eq!(used.len(), 0);
    }

    /// The desktop app solves upload challenges with fvp-core's solver; the
    /// server must accept its answers exactly like the browser widget's.
    #[test]
    fn app_solver_is_accepted_by_the_verifier() {
        let a = Altcha::new(KEY.to_vec()); // real difficulty (MAX_NUMBER)
        let used = UsedChallenges::new(10);
        for seed in 0..3 {
            let c = a.create(1_000_000, &mut StdRng::seed_from_u64(seed));
            // Round-trip through JSON, as the app receives it.
            let app_c: fvp_core::altcha::Challenge = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
            let payload = fvp_core::altcha::solve(&app_c).unwrap();
            let v = a.verify(&payload, 1_000_010).unwrap();
            assert!(used.spend(&v, 1_000_010).is_ok());
            // ...and it's single use like any other.
            assert_eq!(used.spend(&a.verify(&payload, 1_000_011).unwrap(), 1_000_011), Err(AltchaError::AlreadyUsed));
        }
        // A challenge from another key still fails, solver or not.
        let other = Altcha::new(b"another-key-another-key-another-key".to_vec());
        let c = other.create(1_000_000, &mut StdRng::seed_from_u64(9));
        let app_c: fvp_core::altcha::Challenge = serde_json::from_str(&serde_json::to_string(&c).unwrap()).unwrap();
        assert_eq!(a.verify(&fvp_core::altcha::solve(&app_c).unwrap(), 1_000_010), Err(AltchaError::BadSignature));
    }

    #[test]
    fn used_set_full_fails_closed_until_pruned() {
        let used = UsedChallenges::new(2);
        let v = |s: &str, e| Verified { challenge: s.into(), expires: e };
        used.spend(&v("a", 100), 50).unwrap();
        used.spend(&v("b", 100), 50).unwrap();
        assert_eq!(used.spend(&v("c", 100), 50), Err(AltchaError::AlreadyUsed));
        // once the old ones expire there is room again
        assert!(used.spend(&v("c", 300), 150).is_ok());
    }
}
