//! Tauri commands for the FVP Hub (sign-in, find profiles for this file,
//! download, upload, `fvp://` deep links). All network calls run on the
//! blocking pool (`crate::hub` uses blocking `ureq` with 10 s timeouts), so
//! the UI thread never waits. Never logs tokens or passwords.

use std::path::PathBuf;

use parking_lot::Mutex;
use serde::Serialize;
use serde_json::Value;
use tauri::State;

use crate::hub::{self, HubError};
use crate::library::LibraryDb;
use crate::profile::format::{Fingerprint, FreeFile};

async fn blocking<T: Send + 'static>(
    f: impl FnOnce() -> Result<T, HubError> + Send + 'static,
) -> Result<T, HubError> {
    tauri::async_runtime::spawn_blocking(f)
        .await
        .map_err(|_| HubError::local("Something went wrong inside FVP. Please try again."))?
}

#[derive(Serialize)]
pub struct HubAccount {
    pub signed_in: bool,
    pub username: Option<String>,
}

/// The sign-in FVP has stored (no network).
#[tauri::command]
pub async fn hub_status() -> Result<HubAccount, HubError> {
    blocking(|| {
        let c = hub::load_credentials();
        Ok(HubAccount { signed_in: c.is_some(), username: c.map(|c| c.username) })
    })
    .await
}

/// Ask the Hub whether the stored sign-in still works (forgets it if not).
#[tauri::command]
pub async fn hub_check(site: String) -> Result<HubAccount, HubError> {
    blocking(move || {
        let u = hub::check_sign_in(&site)?;
        Ok(HubAccount { signed_in: u.is_some(), username: u })
    })
    .await
}

#[tauri::command]
pub async fn hub_sign_in(site: String, username: String, password: String) -> Result<HubAccount, HubError> {
    crate::log!("hub", "sign-in requested");
    let r = blocking(move || hub::sign_in(&site, &username, &password)).await;
    match &r {
        Ok(_) => crate::log!("hub", "sign-in OK"),
        Err(e) => crate::log!("hub", "sign-in failed: {} ({})", e.code, e.status),
    }
    r.map(|u| HubAccount { signed_in: true, username: Some(u) })
}

#[tauri::command]
pub async fn hub_sign_out(site: String) -> Result<(), HubError> {
    crate::log!("hub", "sign-out");
    blocking(move || hub::sign_out(&site)).await
}

/// Hub profiles matching this fingerprint (no account needed).
#[tauri::command]
pub async fn hub_find_matches(site: String, fingerprint: Fingerprint) -> Result<Value, HubError> {
    crate::log!("hub", "find matches (duration_ms={}, phash_samples={})", fingerprint.duration_ms, fingerprint.phash_samples.len());
    let r = blocking(move || hub::find_matches(&site, &fingerprint)).await;
    match &r {
        Ok(v) => crate::log!("hub", "find matches: {} result(s)", v.as_array().map_or(0, Vec::len)),
        Err(e) => crate::log!("hub", "find matches failed: {} ({})", e.code, e.status),
    }
    r
}

#[tauri::command]
pub async fn hub_profile(site: String, id: i64) -> Result<Value, HubError> {
    blocking(move || hub::profile_summary(&site, id)).await
}

/// Download profile `id` and save it beside `video_path` as
/// `<video stem>.free` (or `<stem> (<profile name>).free`; never overwrites).
#[tauri::command]
pub async fn hub_download(site: String, id: i64, video_path: String, profile_name: String) -> Result<String, HubError> {
    crate::log!("hub", "download profile {id} for {video_path}");
    let r = blocking(move || hub::download_to(&site, id, &PathBuf::from(&video_path), &profile_name)).await;
    match &r {
        Ok(p) => crate::log!("hub", "downloaded to {}", p.display()),
        Err(e) => crate::log!("hub", "download failed: {} ({})", e.code, e.status),
    }
    r.map(|p| p.to_string_lossy().into_owned())
}

/// Upload a profile built by the Creator (same builder as Save).
#[tauri::command]
pub async fn hub_upload(site: String, profile: FreeFile) -> Result<Value, HubError> {
    crate::log!("hub", "upload ({} snips)", profile.payload.snips.len());
    let r = blocking(move || hub::upload(&site, &profile)).await;
    match &r {
        Ok(v) => crate::log!("hub", "upload OK: id={}", v.get("id").cloned().unwrap_or(Value::Null)),
        Err(e) => crate::log!("hub", "upload failed: {} ({})", e.code, e.status),
    }
    r
}

// ---------- deep links ----------

/// An `fvp://…` link FVP was started with, waiting for the UI to mount.
#[derive(Default)]
pub struct PendingDeepLink(pub Mutex<Option<String>>);

/// The first `fvp://` argument in a command line, if any.
pub fn deep_link_arg(argv: &[String]) -> Option<String> {
    argv.iter()
        .skip(1)
        .map(|a| a.trim().trim_matches('"'))
        .find(|a| a.len() <= 512 && a.to_ascii_lowercase().starts_with("fvp://"))
        .map(str::to_string)
}

/// Taken once by the UI when it starts.
#[tauri::command]
pub fn hub_take_pending_deep_link(pending: State<'_, PendingDeepLink>) -> Option<String> {
    pending.0.lock().take()
}

// ---------- library lookup for deep links ----------

#[derive(Serialize, Debug, PartialEq)]
pub struct LibraryCandidate {
    pub path: String,
    pub title: Option<String>,
    pub year: Option<i64>,
    pub matched_by: &'static str,
}

/// Lower case, letters and digits only, single spaces (like the Hub's title
/// normalisation), for comparing titles.
pub fn normalize_title(s: &str) -> String {
    let mut out = String::new();
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if matches!(c, '\'' | '’' | '‘') {
        } else if !out.is_empty() && !out.ends_with(' ') {
            out.push(' ');
        }
    }
    out.trim_end().to_string()
}

/// Video files in the Library for a film: by IMDb id first; if none, by
/// title (+ year when both have one). Missing files are skipped.
#[tauri::command]
pub async fn hub_library_candidates(
    db: State<'_, LibraryDb>,
    imdb_id: Option<String>,
    title: String,
    year: Option<i64>,
) -> Result<Vec<LibraryCandidate>, String> {
    let db = db.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        let conn = db.lock();
        let mut stmt = conn
            .prepare(
                "SELECT f.path, i.movie_title, i.movie_year, i.imdb_id
                 FROM library_files f JOIN library_identities i ON i.id = f.identity_id
                 WHERE f.is_missing = 0",
            )
            .map_err(|e| e.to_string())?;
        let rows: Vec<(String, Option<String>, Option<i64>, Option<String>)> = stmt
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)))
            .and_then(|it| it.collect())
            .map_err(|e| e.to_string())?;
        Ok(pick_candidates(&rows, imdb_id.as_deref(), &title, year))
    })
    .await
    .map_err(|e| e.to_string())?
}

pub fn pick_candidates(
    rows: &[(String, Option<String>, Option<i64>, Option<String>)],
    imdb_id: Option<&str>,
    title: &str,
    year: Option<i64>,
) -> Vec<LibraryCandidate> {
    let imdb = imdb_id.map(|s| s.trim().to_ascii_lowercase()).filter(|s| !s.is_empty());
    if let Some(imdb) = &imdb {
        let hits: Vec<_> = rows
            .iter()
            .filter(|r| r.3.as_deref().map(|i| i.trim().to_ascii_lowercase()) == Some(imdb.clone()))
            .map(|r| LibraryCandidate { path: r.0.clone(), title: r.1.clone(), year: r.2, matched_by: "imdb" })
            .collect();
        if !hits.is_empty() {
            return hits;
        }
    }
    let want = normalize_title(title);
    if want.is_empty() {
        return Vec::new();
    }
    rows.iter()
        .filter(|r| r.1.as_deref().map(normalize_title).as_deref() == Some(want.as_str()))
        .filter(|r| match (year, r.2) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        })
        .map(|r| LibraryCandidate { path: r.0.clone(), title: r.1.clone(), year: r.2, matched_by: "title" })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn deep_link_args() {
        let a = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();
        assert_eq!(deep_link_arg(&a(&["fvp.exe", "fvp://profile/42"])).as_deref(), Some("fvp://profile/42"));
        assert_eq!(deep_link_arg(&a(&["fvp.exe", "\"FVP://profile/42/\""])).as_deref(), Some("FVP://profile/42/"));
        assert_eq!(deep_link_arg(&a(&["fvp://profile/1"])), None); // argv[0] is the exe
        assert_eq!(deep_link_arg(&a(&["fvp.exe", "C:\\movie.mkv"])), None);
    }

    #[test]
    fn library_matching() {
        let rows = vec![
            ("a.mkv".to_string(), Some("Schindler's List".to_string()), Some(1993), Some("tt0108052".to_string())),
            ("b.mkv".to_string(), Some("Schindlers List".to_string()), Some(1993), None),
            ("c.mkv".to_string(), Some("The Rock".to_string()), Some(1996), None),
            ("d.mkv".to_string(), Some("The Rock".to_string()), Some(2007), None),
        ];
        let by_imdb = pick_candidates(&rows, Some("TT0108052"), "whatever", None);
        assert_eq!(by_imdb.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), vec!["a.mkv"]);
        assert_eq!(by_imdb[0].matched_by, "imdb");
        // Unknown IMDb id: falls back to the title.
        let by_title = pick_candidates(&rows, Some("tt9999999"), "Schindler’s List", Some(1993));
        assert_eq!(by_title.iter().map(|c| c.path.as_str()).collect::<Vec<_>>(), vec!["a.mkv", "b.mkv"]);
        // Year narrows it.
        assert_eq!(pick_candidates(&rows, None, "the rock", Some(1996)).len(), 1);
        assert_eq!(pick_candidates(&rows, None, "the rock", None).len(), 2);
        assert!(pick_candidates(&rows, None, "!!!", None).is_empty());
    }
}
