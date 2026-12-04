//! Session cookie `fvp_session` and session tokens.
//!
//! The token is 32 random bytes, base64url (43 chars). Only its SHA-256 is
//! stored (`sessions.id_hash`); the raw token lives only in the cookie.

use axum::http::{header, HeaderMap};
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use rand::RngCore;
use sha2::{Digest, Sha256};

pub const NAME: &str = "fvp_session";
pub const SESSION_DAYS: i64 = 30;
pub const MAX_AGE_SECS: i64 = SESSION_DAYS * 24 * 60 * 60;
const TOKEN_LEN: usize = 43;

pub fn new_token() -> String {
    let mut b = [0u8; 32];
    rand::rngs::OsRng.fill_bytes(&mut b);
    URL_SAFE_NO_PAD.encode(b)
}

pub fn hash_token(token: &str) -> [u8; 32] {
    Sha256::digest(token.as_bytes()).into()
}

pub fn token_looks_valid(t: &str) -> bool {
    t.len() == TOKEN_LEN && t.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn attrs(secure: bool) -> &'static str {
    if secure {
        "Path=/; HttpOnly; SameSite=Lax; Secure"
    } else {
        "Path=/; HttpOnly; SameSite=Lax"
    }
}

/// `Set-Cookie` value that stores the session for 30 days.
pub fn build(token: &str, secure: bool) -> String {
    format!("{NAME}={token}; Max-Age={MAX_AGE_SECS}; {}", attrs(secure))
}

/// `Set-Cookie` value that removes the session cookie.
pub fn clear(secure: bool) -> String {
    format!("{NAME}=; Max-Age=0; {}", attrs(secure))
}

/// The session token from the request's `Cookie` header(s), if well-formed.
pub fn read(headers: &HeaderMap) -> Option<String> {
    headers
        .get_all(header::COOKIE)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(';'))
        .filter_map(|pair| pair.trim().split_once('='))
        .find(|(k, _)| *k == NAME)
        .map(|(_, v)| v.trim().to_string())
        .filter(|v| token_looks_valid(v))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    #[test]
    fn build_secure_cookie() {
        let t = new_token();
        let c = build(&t, true);
        assert_eq!(c, format!("fvp_session={t}; Max-Age=2592000; Path=/; HttpOnly; SameSite=Lax; Secure"));
    }

    #[test]
    fn build_dev_cookie_and_clear() {
        assert!(!build("x", false).contains("Secure"));
        assert_eq!(clear(true), "fvp_session=; Max-Age=0; Path=/; HttpOnly; SameSite=Lax; Secure");
    }

    #[test]
    fn tokens_are_random_and_well_formed() {
        let a = new_token();
        let b = new_token();
        assert_ne!(a, b);
        assert!(token_looks_valid(&a));
        assert_eq!(hash_token(&a).len(), 32);
        assert_ne!(hash_token(&a), hash_token(&b));
    }

    #[test]
    fn read_from_cookie_header() {
        let t = new_token();
        let mut h = HeaderMap::new();
        h.append(header::COOKIE, HeaderValue::from_static("theme=dark"));
        h.append(header::COOKIE, HeaderValue::from_str(&format!("a=1; {NAME}={t}; b=2")).unwrap());
        assert_eq!(read(&h), Some(t));
    }

    #[test]
    fn read_rejects_junk() {
        let mut h = HeaderMap::new();
        h.insert(header::COOKIE, HeaderValue::from_static("fvp_session=short"));
        assert_eq!(read(&h), None);
        h.insert(header::COOKIE, HeaderValue::from_static("other_fvp_session=abc"));
        assert_eq!(read(&h), None);
        assert_eq!(read(&HeaderMap::new()), None);
    }
}
