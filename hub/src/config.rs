//! Configuration from environment variables. Fails fast, listing every problem at once.

use std::net::SocketAddr;
use std::path::PathBuf;

#[derive(Clone)]
pub struct Config {
    pub database_url: String,
    pub altcha_key: Vec<u8>,
    /// e.g. "https://freedomvideoplayer.online" (no trailing slash). State-changing
    /// requests must carry exactly this `Origin`.
    pub site_origin: String,
    pub bind_addr: SocketAddr,
    pub cookie_secure: bool,
    /// Where uploaded profile files live (`<sha256>.free`). Default /data/profiles.
    pub profile_dir: PathBuf,
}

// Deliberately no Debug derive: DATABASE_URL holds a password and the key is secret.

pub const MIN_ALTCHA_KEY_BYTES: usize = 32;
pub const DEFAULT_PROFILE_DIR: &str = "/data/profiles";

impl Config {
    pub fn from_env() -> Result<Self, String> {
        Self::from_lookup(|k| std::env::var(k).ok())
    }

    pub fn from_lookup(get: impl Fn(&str) -> Option<String>) -> Result<Self, String> {
        let mut errors: Vec<String> = Vec::new();
        let non_empty = |k: &str| get(k).map(|v| v.trim().to_string()).filter(|v| !v.is_empty());

        let database_url = non_empty("DATABASE_URL").unwrap_or_else(|| {
            errors.push("DATABASE_URL is required (postgres://user:password@host:5432/db)".into());
            String::new()
        });
        if !database_url.is_empty()
            && !(database_url.starts_with("postgres://") || database_url.starts_with("postgresql://"))
        {
            errors.push("DATABASE_URL must start with postgres:// or postgresql://".into());
        }

        let altcha_key = match get("ALTCHA_HMAC_KEY") {
            None => {
                errors.push(format!(
                    "ALTCHA_HMAC_KEY is required (a random secret of at least {MIN_ALTCHA_KEY_BYTES} bytes, e.g. `openssl rand -hex 32`)"
                ));
                Vec::new()
            }
            Some(v) if v.len() < MIN_ALTCHA_KEY_BYTES => {
                errors.push(format!(
                    "ALTCHA_HMAC_KEY is too short ({} bytes); it must be at least {MIN_ALTCHA_KEY_BYTES} bytes",
                    v.len()
                ));
                Vec::new()
            }
            Some(v) => v.into_bytes(),
        };

        let site_origin = match non_empty("SITE_ORIGIN") {
            None => {
                errors.push("SITE_ORIGIN is required (e.g. https://freedomvideoplayer.online)".into());
                String::new()
            }
            Some(v) => {
                let v = v.trim_end_matches('/').to_string();
                match parse_origin(&v) {
                    Ok(()) => v,
                    Err(e) => {
                        errors.push(format!("SITE_ORIGIN {e}"));
                        String::new()
                    }
                }
            }
        };

        let bind_addr = match non_empty("BIND_ADDR") {
            None => SocketAddr::from(([0, 0, 0, 0], 8080)),
            Some(v) => v.parse().unwrap_or_else(|_| {
                errors.push(format!("BIND_ADDR '{v}' is not a valid address like 0.0.0.0:8080"));
                SocketAddr::from(([0, 0, 0, 0], 8080))
            }),
        };

        let cookie_secure = match non_empty("COOKIE_SECURE").map(|v| v.to_ascii_lowercase()) {
            None => true,
            Some(v) if matches!(v.as_str(), "true" | "1" | "yes" | "on") => true,
            Some(v) if matches!(v.as_str(), "false" | "0" | "no" | "off") => false,
            Some(v) => {
                errors.push(format!("COOKIE_SECURE '{v}' must be true or false"));
                true
            }
        };

        let profile_dir = PathBuf::from(non_empty("PROFILE_DIR").unwrap_or_else(|| DEFAULT_PROFILE_DIR.to_string()));

        if errors.is_empty() {
            Ok(Config { database_url, altcha_key, site_origin, bind_addr, cookie_secure, profile_dir })
        } else {
            Err(errors.iter().map(|e| format!("  - {e}")).collect::<Vec<_>>().join("\n"))
        }
    }
}

/// An origin is scheme://host[:port] with no path, query or credentials.
fn parse_origin(v: &str) -> Result<(), &'static str> {
    let rest = v
        .strip_prefix("https://")
        .or_else(|| v.strip_prefix("http://"))
        .ok_or("must start with https:// (or http:// for local development)")?;
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', ' ']) {
        return Err("must be just scheme://host[:port], with no path");
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn cfg(pairs: &[(&str, &str)]) -> Result<Config, String> {
        let m: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
        Config::from_lookup(|k| m.get(k).cloned())
    }

    const KEY: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn minimal_valid() {
        let c = cfg(&[
            ("DATABASE_URL", "postgres://u:p@db/fvp"),
            ("ALTCHA_HMAC_KEY", KEY),
            ("SITE_ORIGIN", "https://freedomvideoplayer.online/"),
        ])
        .unwrap();
        assert_eq!(c.site_origin, "https://freedomvideoplayer.online");
        assert_eq!(c.bind_addr.to_string(), "0.0.0.0:8080");
        assert!(c.cookie_secure);
        assert_eq!(c.profile_dir, PathBuf::from("/data/profiles"));
    }

    #[test]
    fn reports_every_missing_var() {
        let e = cfg(&[]).err().unwrap();
        assert!(e.contains("DATABASE_URL"));
        assert!(e.contains("ALTCHA_HMAC_KEY"));
        assert!(e.contains("SITE_ORIGIN"));
    }

    #[test]
    fn short_key_and_bad_origin_refused() {
        let e = cfg(&[
            ("DATABASE_URL", "postgres://u:p@db/fvp"),
            ("ALTCHA_HMAC_KEY", "short"),
            ("SITE_ORIGIN", "https://example.com/path"),
        ])
        .err()
        .unwrap();
        assert!(e.contains("too short"));
        assert!(e.contains("no path"));
    }

    #[test]
    fn cookie_secure_false_for_dev() {
        let c = cfg(&[
            ("DATABASE_URL", "postgres://u:p@localhost/fvp"),
            ("ALTCHA_HMAC_KEY", KEY),
            ("SITE_ORIGIN", "http://localhost:4321"),
            ("COOKIE_SECURE", "false"),
            ("BIND_ADDR", "127.0.0.1:9000"),
            ("PROFILE_DIR", "C:/tmp/fvp-profiles"),
        ])
        .unwrap();
        assert_eq!(c.profile_dir, PathBuf::from("C:/tmp/fvp-profiles"));
        assert!(!c.cookie_secure);
        assert_eq!(c.bind_addr.port(), 9000);
    }
}
