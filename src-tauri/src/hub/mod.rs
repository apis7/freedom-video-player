//! FVP Hub client: the app's side of the profile-sharing website.
//!
//! Every call goes from here (never the webview) over HTTPS with `ureq`
//! (blocking, rustls), so the Tauri commands wrap these in `spawn_blocking`.
//! 10-second timeouts; errors come back as a `HubError` with a code the UI
//! can act on and a message it can show as-is.
//!
//! The site address is passed in by the frontend (`src/siteConfig.ts`,
//! FVP_SITE_URL, the one place it's written) and checked here.
//!
//! Sign-in: `POST /api/app/login` returns a token; it's kept in the OS
//! credential store (Windows Credential Manager) via the `keyring` crate,
//! never in a file and never in the logs.

use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::Duration;

use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::profile::format::{Fingerprint, FreeFile};

const TIMEOUT: Duration = Duration::from_secs(10);
/// Uploads carry the whole profile; allow a little longer to send it.
const UPLOAD_TIMEOUT: Duration = Duration::from_secs(30);
/// Largest `.free` the Hub serves (it stores at most 768 KiB); refuse more.
const MAX_DOWNLOAD_BYTES: u64 = 1024 * 1024;
const MAX_JSON_BYTES: u64 = 2 * 1024 * 1024;

const KEYRING_SERVICE: &str = "Freedom Video Player - FVP Hub";
const KEYRING_USER: &str = "app-sign-in";

/// An error the UI can show. `code` values the UI acts on:
/// `network`, `not_signed_in` (local: no token), `unauthorized` (the Hub
/// refused the token; it has been forgotten), `duplicate` (with
/// `profile_id`), `rate_limited`, plus the Hub's own error codes.
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct HubError {
    pub code: String,
    pub message: String,
    pub status: u16,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub profile_id: Option<i64>,
}

impl HubError {
    pub fn new(code: &str, message: impl Into<String>) -> Self {
        HubError { code: code.into(), message: message.into(), status: 0, profile_id: None }
    }
    fn network() -> Self {
        Self::new("network", "Can’t reach the FVP Hub. Check your internet connection and try again.")
    }
    pub fn not_signed_in() -> Self {
        Self::new("not_signed_in", "Sign in to the FVP Hub first.")
    }
    fn bad_response() -> Self {
        Self::new("bad_response", "The FVP Hub sent an answer FVP doesn’t understand. Please try again later.")
    }
    pub fn local(message: impl Into<String>) -> Self {
        Self::new("local", message)
    }
}

// ---------- site address ----------

/// The Hub's base URL, without a trailing slash. Only https, except plain
/// http to this computer (local development of the website).
pub fn base_url(site: &str) -> Result<String, HubError> {
    let s = site.trim().trim_end_matches('/');
    let ok = s.starts_with("https://")
        || s.starts_with("http://localhost:")
        || s == "http://localhost"
        || s.starts_with("http://127.0.0.1:")
        || s == "http://127.0.0.1";
    if !ok || s.contains(['?', '#', ' ']) {
        return Err(HubError::local("The FVP Hub address is not valid."));
    }
    Ok(s.to_string())
}

// ---------- HTTP ----------

fn agent(timeout: Duration) -> ureq::Agent {
    ureq::AgentBuilder::new()
        .timeout(timeout)
        .user_agent(&format!("FreedomVideoPlayer/{}", env!("CARGO_PKG_VERSION")))
        .build()
}

#[derive(Deserialize)]
struct ErrorBody {
    #[serde(default)]
    error: String,
    #[serde(default)]
    message: String,
    #[serde(default)]
    profile_id: Option<i64>,
}

/// Turn the Hub's `{ error, message }` JSON (or anything else) into a HubError.
fn status_error(status: u16, body: &str) -> HubError {
    let parsed: Option<ErrorBody> = serde_json::from_str(body).ok();
    let (code, message, profile_id) = match parsed {
        Some(b) if !b.message.is_empty() => (if b.error.is_empty() { "error".into() } else { b.error }, b.message, b.profile_id),
        _ => (
            "error".to_string(),
            match status {
                502..=504 => "The FVP Hub is not available right now. Please try again in a few minutes.".to_string(),
                _ => format!("The FVP Hub answered with an error ({status}). Please try again later."),
            },
            None,
        ),
    };
    HubError { code, message, status, profile_id }
}

fn send(result: Result<ureq::Response, ureq::Error>) -> Result<ureq::Response, HubError> {
    match result {
        Ok(r) => Ok(r),
        Err(ureq::Error::Status(status, resp)) => {
            let mut body = String::new();
            let _ = resp.into_reader().take(64 * 1024).read_to_string(&mut body);
            Err(status_error(status, &body))
        }
        Err(ureq::Error::Transport(_)) => Err(HubError::network()),
    }
}

fn read_json(resp: ureq::Response) -> Result<Value, HubError> {
    let mut buf = Vec::new();
    resp.into_reader()
        .take(MAX_JSON_BYTES)
        .read_to_end(&mut buf)
        .map_err(|_| HubError::network())?;
    serde_json::from_slice(&buf).map_err(|_| HubError::bad_response())
}

/// A 401 means the token is dead (expired, revoked, password changed):
/// forget it so the UI shows "signed out".
fn on_auth_error(e: HubError) -> HubError {
    if e.status == 401 {
        let _ = forget_credentials();
        return HubError {
            code: "unauthorized".into(),
            message: "Your FVP Hub sign-in has ended. Please sign in again.".into(),
            status: 401,
            profile_id: None,
        };
    }
    e
}

// ---------- credentials ----------

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Credentials {
    pub username: String,
    pub token: String,
}

fn entry() -> Result<keyring::Entry, HubError> {
    keyring::Entry::new(KEYRING_SERVICE, KEYRING_USER)
        .map_err(|_| HubError::local("FVP can’t use Windows Credential Manager to keep your sign-in."))
}

pub fn load_credentials() -> Option<Credentials> {
    let secret = entry().ok()?.get_password().ok()?;
    serde_json::from_str(&secret).ok()
}

fn store_credentials(c: &Credentials) -> Result<(), HubError> {
    let json = serde_json::to_string(c).map_err(|_| HubError::local("Couldn’t save your sign-in."))?;
    entry()?
        .set_password(&json)
        .map_err(|_| HubError::local("Couldn’t save your sign-in in Windows Credential Manager."))
}

pub fn forget_credentials() -> Result<(), HubError> {
    match entry()?.delete_credential() {
        Ok(()) | Err(keyring::Error::NoEntry) => Ok(()),
        Err(_) => Err(HubError::local("Couldn’t remove your sign-in from Windows Credential Manager.")),
    }
}

fn require_credentials() -> Result<Credentials, HubError> {
    load_credentials().ok_or_else(HubError::not_signed_in)
}

/// What the account page shows as "Signed in on: …": this computer's name.
pub fn device_name() -> String {
    let name = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_default();
    let name: String = name.trim().chars().filter(|c| !c.is_control()).take(80).collect();
    if name.is_empty() {
        "FVP desktop app".into()
    } else {
        name
    }
}

// ---------- API calls ----------

pub fn sign_in(site: &str, username: &str, password: &str) -> Result<String, HubError> {
    let base = base_url(site)?;
    let resp = send(agent(TIMEOUT).post(&format!("{base}/api/app/login")).send_json(serde_json::json!({
        "username": username.trim(),
        "password": password,
        "device_name": device_name(),
    })))?;
    let v = read_json(resp)?;
    let token = v.get("token").and_then(Value::as_str).ok_or_else(HubError::bad_response)?.to_string();
    let username = v.get("username").and_then(Value::as_str).ok_or_else(HubError::bad_response)?.to_string();
    store_credentials(&Credentials { username: username.clone(), token })?;
    Ok(username)
}

/// Ends the sign-in on the Hub (best effort) and forgets it here (always).
pub fn sign_out(site: &str) -> Result<(), HubError> {
    if let Some(c) = load_credentials() {
        if let Ok(base) = base_url(site) {
            let _ = agent(TIMEOUT)
                .post(&format!("{base}/api/app/logout"))
                .set("Authorization", &format!("Bearer {}", c.token))
                .send_json(serde_json::json!({}));
        }
    }
    forget_credentials()
}

/// Checks the stored sign-in with the Hub. `Ok(None)` when signed out (or
/// the Hub refused the token, which is then forgotten).
pub fn check_sign_in(site: &str) -> Result<Option<String>, HubError> {
    let Some(c) = load_credentials() else { return Ok(None) };
    let base = base_url(site)?;
    match send(
        agent(TIMEOUT)
            .get(&format!("{base}/api/account/me"))
            .set("Authorization", &format!("Bearer {}", c.token))
            .call(),
    ) {
        Ok(resp) => {
            let v = read_json(resp)?;
            Ok(v.get("username").and_then(Value::as_str).map(str::to_string).or(Some(c.username)))
        }
        Err(e) if e.status == 401 => {
            let _ = forget_credentials();
            Ok(None)
        }
        Err(e) => Err(e),
    }
}

/// Hub profiles for a video, from its fingerprint. Only the content part
/// is sent: never the file name or size.
pub fn find_matches(site: &str, fp: &Fingerprint) -> Result<Value, HubError> {
    let base = base_url(site)?;
    let resp = send(agent(TIMEOUT).post(&format!("{base}/api/match")).send_json(serde_json::json!({
        "duration_ms": fp.duration_ms,
        "container": fp.container,
        "codec": fp.codec,
        "phash_samples": fp.phash_samples,
    })))?;
    let v = read_json(resp)?;
    v.get("matches").cloned().filter(Value::is_array).ok_or_else(HubError::bad_response)
}

pub fn profile_summary(site: &str, id: i64) -> Result<Value, HubError> {
    let base = base_url(site)?;
    read_json(send(agent(TIMEOUT).get(&format!("{base}/api/profiles/{id}")).call())?)
}

/// Download a profile and save it beside the video (never overwriting).
/// Returns the new file's path.
pub fn download_to(site: &str, id: i64, video_path: &Path, profile_name: &str) -> Result<PathBuf, HubError> {
    let creds = require_credentials()?;
    let base = base_url(site)?;
    let resp = send(
        agent(TIMEOUT)
            .get(&format!("{base}/api/profiles/{id}/download"))
            .set("Authorization", &format!("Bearer {}", creds.token))
            .call(),
    )
    .map_err(on_auth_error)?;
    let mut bytes = Vec::new();
    resp.into_reader()
        .take(MAX_DOWNLOAD_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| HubError::network())?;
    if bytes.len() as u64 > MAX_DOWNLOAD_BYTES {
        return Err(HubError::local("That profile file is larger than FVP accepts."));
    }
    // Only ever write a profile FVP can load.
    let file: FreeFile = serde_json::from_slice(&bytes)
        .map_err(|_| HubError::local("The downloaded file isn’t a valid FVP profile."))?;
    file.validate()
        .map_err(|e| HubError::local(format!("The downloaded profile didn’t pass FVP’s checks: {e}.")))?;

    let folder = video_path.parent().ok_or_else(|| HubError::local("The video has no folder."))?;
    let stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| HubError::local("The video has no file name."))?;
    write_new_file(folder, stem, profile_name, &bytes)
}

/// Write `bytes` to the first free name from `candidate_names`, atomically
/// refusing to replace anything that exists (create_new).
fn write_new_file(folder: &Path, stem: &str, profile_name: &str, bytes: &[u8]) -> Result<PathBuf, HubError> {
    use std::io::Write;
    for name in candidate_names(stem, profile_name) {
        let path = folder.join(&name);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Ok(mut f) => {
                if let Err(e) = f.write_all(bytes).and_then(|_| f.sync_all()) {
                    drop(f);
                    let _ = std::fs::remove_file(&path);
                    return Err(HubError::local(format!("Couldn’t save the profile next to the video: {e}")));
                }
                return Ok(path);
            }
            Err(e) if e.kind() == std::io::ErrorKind::AlreadyExists => continue,
            Err(e) => return Err(HubError::local(format!("Couldn’t save the profile next to the video: {e}"))),
        }
    }
    Err(HubError::local("There are already too many profiles with this name next to the video."))
}

/// Profile name made safe for a Windows file name.
fn safe_part(s: &str) -> String {
    let s: String = s
        .chars()
        .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { ' ' } else { c })
        .collect();
    let s = s.split_whitespace().collect::<Vec<_>>().join(" ");
    let s: String = s.chars().take(80).collect();
    s.trim_matches(|c: char| c == '.' || c == ' ').to_string()
}

/// `<stem>.free`, then `<stem> (<profile name>).free`, then numbered.
pub fn candidate_names(stem: &str, profile_name: &str) -> Vec<String> {
    let name = safe_part(profile_name);
    let tagged = if name.is_empty() { format!("{stem} (FVP Hub)") } else { format!("{stem} ({name})") };
    let mut v = vec![format!("{stem}.free"), format!("{tagged}.free")];
    for n in 2..=50 {
        v.push(format!("{tagged} {n}.free"));
    }
    v
}

/// Upload a profile. Solves the Hub's proof-of-work captcha first (the
/// app's stand-in for the website's anti-robot widget). Returns
/// `{ id, movie_id, version }`.
pub fn upload(site: &str, file: &FreeFile) -> Result<Value, HubError> {
    let creds = require_credentials()?;
    let base = base_url(site)?;
    let challenge: fvp_core::altcha::Challenge =
        serde_json::from_value(read_json(send(agent(TIMEOUT).get(&format!("{base}/api/captcha/challenge")).call())?)?)
            .map_err(|_| HubError::bad_response())?;
    let altcha = fvp_core::altcha::solve(&challenge)
        .map_err(|_| HubError::local("FVP couldn’t complete the FVP Hub’s anti-robot check. Please try again."))?;
    let free = serde_json::to_string(file).map_err(|_| HubError::local("Couldn’t prepare the profile."))?;
    let resp = send(
        agent(UPLOAD_TIMEOUT)
            .post(&format!("{base}/api/profiles"))
            .set("Authorization", &format!("Bearer {}", creds.token))
            .send_json(serde_json::json!({ "free": free, "altcha": altcha })),
    )
    .map_err(on_auth_error)?;
    read_json(resp)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn site_addresses() {
        assert_eq!(base_url("https://freedomvideoplayer.online/").unwrap(), "https://freedomvideoplayer.online");
        assert_eq!(base_url("http://localhost:4321").unwrap(), "http://localhost:4321");
        assert!(base_url("http://freedomvideoplayer.online").is_err());
        assert!(base_url("ftp://x").is_err());
        assert!(base_url("https://x/?a").is_err());
        assert!(base_url("").is_err());
    }

    #[test]
    fn error_bodies() {
        let e = status_error(409, r#"{"error":"duplicate","message":"This profile is already on the Hub.","profile_id":42}"#);
        assert_eq!((e.code.as_str(), e.status, e.profile_id), ("duplicate", 409, Some(42)));
        assert_eq!(e.message, "This profile is already on the Hub.");
        let e = status_error(503, "<html>");
        assert_eq!(e.code, "error");
        assert!(e.message.contains("not available"));
    }

    #[test]
    fn file_names_never_collide() {
        let names = candidate_names("The Movie (1999)", "Family: \"Clean\"?");
        assert_eq!(names[0], "The Movie (1999).free");
        assert_eq!(names[1], "The Movie (1999) (Family Clean).free");
        assert_eq!(names[2], "The Movie (1999) (Family Clean) 2.free");
        assert_eq!(candidate_names("m", "  ..  ")[1], "m (FVP Hub).free");

        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("m.free"), "existing").unwrap();
        let p = write_new_file(dir.path(), "m", "Clean", b"new").unwrap();
        assert_eq!(p.file_name().unwrap(), "m (Clean).free");
        assert_eq!(std::fs::read_to_string(dir.path().join("m.free")).unwrap(), "existing");
        let p2 = write_new_file(dir.path(), "m", "Clean", b"newer").unwrap();
        assert_eq!(p2.file_name().unwrap(), "m (Clean) 2.free");
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "new");
    }
}
