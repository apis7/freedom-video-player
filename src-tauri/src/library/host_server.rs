//! Library Networking Phase 2 — Host HTTP server.
//!
//! When this install runs as the **Host**, an axum server listens on
//! the LAN for Client requests. Clients hit `POST /v1/ipc/<command>`
//! with a JSON body of args; the server authenticates via the
//! `X-FVP-Auth` header (token shared via the home folder's
//! `auth-token` file) and dispatches to one of an allow-listed set of
//! library commands.
//!
//! Phase 2a (this build) starts the server, exposes a small set of
//! read endpoints + a couple of writes, and writes the
//! `host-discovery.json` Clients use to find us. Phase 2b will widen
//! the allow-list to cover the full IPC surface and add mDNS
//! announcement. Phase 3 layers in the offline-read-only mode.
//!
//! Architectural note: we DO NOT serialize the entire Tauri command
//! surface here. Each allow-listed entry has a small free function
//! that calls the same underlying logic the Tauri command does, but
//! takes plain types so it can run from the HTTP context. Commands
//! that mutate per-install settings (mode, home folder, auth token
//! itself) are deliberately NOT exposed — only the Host's owner
//! should be able to flip those.

use axum::{
    extract::{Path as AxumPath, Query as AxumQuery, State as AxumState},
    http::{header, HeaderMap, StatusCode},
    response::IntoResponse,
    routing::{get, post},
    Json, Router,
};
use std::collections::HashMap;
use serde::Serialize;
use serde_json::{json, Value};
use std::net::SocketAddr;
use std::sync::Arc;
use tokio::sync::oneshot;

use crate::library::db::LibraryDb;

/// Default port the Host binds when no other port is configured.
/// Chosen in the IANA ephemeral range so it rarely collides with
/// well-known services. Configurable later via settings if a user
/// has a conflict.
pub const DEFAULT_HOST_PORT: u16 = 42171;

/// Wire version of the host protocol. Phase-2a is v1; we bump this
/// when the request/response shape changes in a non-backward-compatible
/// way. Clients send this in the URL (`/v1/...`); a mismatched Client
/// gets a clear 404 instead of subtle silent breakage.
pub const PROTOCOL_VERSION: u32 = 1;

/// `library_settings` key for the optional read-only device key. Absent
/// = the option is OFF and no read-only key is accepted. Host-only: never
/// written to the home folder and never returned by the remote
/// `get_settings`. See "Read-only key (optional)" in
/// md_files/library-host-protocol-v1.md.
pub const HOST_READONLY_TOKEN_KEY: &str = "host_readonly_token";

/// Live copy of the read-only key the running server accepts. Seeded from
/// the DB in `start()` and updated by the Settings commands, so turning
/// the option on/off or regenerating takes effect without a server bounce.
static READONLY_TOKEN: std::sync::RwLock<Option<String>> = std::sync::RwLock::new(None);

/// Replace the read-only key the server accepts (`None` = option off).
pub fn set_readonly_token(tok: Option<String>) {
    let tok = tok.filter(|t| !t.is_empty());
    if let Ok(mut g) = READONLY_TOKEN.write() {
        *g = tok;
    }
}

fn current_readonly_token() -> Option<String> {
    READONLY_TOKEN.read().ok().and_then(|g| g.clone())
}

/// Which key authenticated a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Access {
    Full,
    ReadOnly,
}

/// Constant-time check of `provided` against the full token, then the
/// read-only token (only when the option is on, i.e. `readonly` is Some).
/// Shortest key the Host accepts or serves with. Real keys are 64 hex chars;
/// this refuses empty and toy keys (an empty key used to match an empty
/// stored token — audit 2026-12-23 H3).
pub const MIN_TOKEN_LEN: usize = 32;

fn authenticate(provided: &str, full: &str, readonly: Option<&str>) -> Option<Access> {
    if provided.len() < MIN_TOKEN_LEN {
        return None;
    }
    if full.len() >= MIN_TOKEN_LEN && ct_eq(provided.as_bytes(), full.as_bytes()) {
        return Some(Access::Full);
    }
    match readonly {
        Some(ro) if ro.len() >= MIN_TOKEN_LEN && ct_eq(provided.as_bytes(), ro.as_bytes()) => {
            Some(Access::ReadOnly)
        }
        _ => None,
    }
}

/// Commands a read-only key may call: every `read` command in the spec's
/// allow-list plus the playback-tracking writes a player needs (watch
/// progress, mark watched / unwatched, open log, and the `.free`-sibling
/// refresh that runs on every file open). Everything else is 403.
const READONLY_COMMANDS: &[&str] = &[
    // reads
    "list_items",
    "list_folders",
    "list_collections",
    "list_series",
    "get_settings",
    "get_row",
    "find_file_by_path",
    "find_duplicates",
    "find_probable_pairs",
    "analytics",
    "roulette_pick",
    "suggest_next",
    "profile_creator_suggest",
    "smart_tmdb_search",
    "trash_preview",
    // playback tracking
    "set_watch_progress",
    "mark_watched",
    "reset_progress",
    "log_open",
    "refresh_profile_status",
];

fn readonly_allows(command: &str) -> bool {
    READONLY_COMMANDS.contains(&command)
}

#[derive(Clone)]
struct HostState {
    db: LibraryDb,
    token: String,
    // AppHandle is needed by handlers that go through the
    // orchestrator (add_folder, rescan, etc.) — those emit Tauri
    // events. Cheap to clone.
    app: tauri::AppHandle,
}

/// Live handle to a running host server. Holding it keeps the
/// server alive; dropping it (or calling `shutdown()`) signals
/// graceful shutdown.
pub struct HostServerHandle {
    addr: SocketAddr,
    shutdown_tx: Option<oneshot::Sender<()>>,
}

impl HostServerHandle {
    pub fn addr(&self) -> SocketAddr {
        self.addr
    }
    pub fn shutdown(mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

impl Drop for HostServerHandle {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.send(());
        }
    }
}

/// Bind a TCP socket and start the axum server in a background task
/// on Tauri's tokio runtime. Returns immediately with the bound
/// address (so we can write `host-discovery.json` synchronously).
pub fn start(
    db: LibraryDb,
    token: String,
    port: u16,
    app: tauri::AppHandle,
) -> Result<HostServerHandle, String> {
    if token.len() < MIN_TOKEN_LEN {
        return Err("Host key is missing or too short; regenerate it in Library settings.".into());
    }
    // Bind synchronously with std so we can fail fast + report the
    // real bound port back to the caller before any async work
    // begins. tokio takes ownership after we set it non-blocking.
    let addr: SocketAddr = ([0u8, 0, 0, 0], port).into();
    let std_listener = std::net::TcpListener::bind(addr)
        .map_err(|e| format!("bind {addr}: {e} (port in use?)"))?;
    std_listener
        .set_nonblocking(true)
        .map_err(|e| format!("set non-blocking: {e}"))?;
    let local_addr = std_listener
        .local_addr()
        .map_err(|e| format!("local_addr: {e}"))?;
    let tokio_listener = tokio::net::TcpListener::from_std(std_listener)
        .map_err(|e| format!("convert to tokio listener: {e}"))?;

    // Seed the read-only key from the DB (absent = option off).
    match db.try_lock_for(std::time::Duration::from_secs(2)) {
        Some(conn) => {
            let ro = crate::library::db::get_setting(&conn, HOST_READONLY_TOKEN_KEY)
                .ok()
                .flatten();
            drop(conn);
            crate::log!(
                "library:host",
                "read-only device key: {}",
                if ro.is_some() { "on" } else { "off" }
            );
            set_readonly_token(ro);
        }
        None => crate::log!("library:host", "start: DB busy, read-only key state unchanged"),
    }
    let state = Arc::new(HostState { db, token, app });
    let app = Router::new()
        .route("/v1/health", get(health))
        .route("/v1/ipc/:command", post(ipc_dispatch))
        // Poster/thumbnail serving for Clients. Path is in a query
        // arg; auth is too (image tags can't send custom headers, so
        // we accept the token via ?auth=). Restricted to known cache
        // dirs server-side to block traversal.
        .route("/v1/poster", get(serve_poster))
        .with_state(state);

    let (tx, rx) = oneshot::channel::<()>();

    crate::log!(
        "library:host",
        "starting HTTP server on {} (protocol v{})",
        local_addr,
        PROTOCOL_VERSION
    );

    tauri::async_runtime::spawn(async move {
        let result = axum::serve(tokio_listener, app)
            .with_graceful_shutdown(async move {
                let _ = rx.await;
            })
            .await;
        match result {
            Ok(()) => {
                crate::log!("library:host", "HTTP server exited cleanly");
            }
            Err(e) => {
                crate::log!("library:host", "HTTP server error: {e}");
            }
        }
    });

    Ok(HostServerHandle {
        addr: local_addr,
        shutdown_tx: Some(tx),
    })
}

/// Try to pick the LAN IPv4 to advertise in `host-discovery.json`.
/// Falls back to `127.0.0.1` if we can't determine an interface — in
/// that case Client devices on other machines won't reach us, but the
/// Host still runs (and a local Client on the same box still works).
pub fn detect_lan_ip() -> String {
    match local_ip_address::local_ip() {
        Ok(ip) => ip.to_string(),
        Err(e) => {
            crate::log!(
                "library:host",
                "detect_lan_ip: falling back to 127.0.0.1 ({e})"
            );
            "127.0.0.1".to_string()
        }
    }
}

#[derive(Serialize)]
struct DiscoveryFile<'a> {
    version: u32,
    host: &'a str,
    port: u16,
    protocol: u32,
    fvp_version: &'a str,
    updated_at: i64,
}

/// Write `host-discovery.json` into the home folder so Clients can
/// find us without manual configuration. Overwrites any existing file
/// (the placeholder Phase 1 writes, or a stale entry from a previous
/// Host instance).
pub fn write_discovery_file(
    home: &std::path::Path,
    host_ip: &str,
    port: u16,
) -> std::io::Result<()> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let payload = DiscoveryFile {
        version: 1,
        host: host_ip,
        port,
        protocol: PROTOCOL_VERSION,
        fvp_version: env!("CARGO_PKG_VERSION"),
        updated_at: now,
    };
    // Don't fall back to an empty string on serialization failure —
    // an empty file silently breaks Client auto-discovery. Map it to
    // a real I/O error so the caller can log and surface.
    let json = serde_json::to_string_pretty(&payload).map_err(|e| {
        std::io::Error::new(std::io::ErrorKind::Other, format!("serialize discovery: {e}"))
    })?;
    std::fs::write(home.join("host-discovery.json"), json)?;
    crate::log!(
        "library:host",
        "wrote host-discovery.json: host={host_ip} port={port} protocol=v{PROTOCOL_VERSION}"
    );
    Ok(())
}

// ── HTTP handlers ────────────────────────────────────────────────────

async fn health(
    AxumState(state): AxumState<Arc<HostState>>,
) -> impl IntoResponse {
    // Health is intentionally UNAUTHENTICATED — Clients use it to
    // verify reachability before they have a token configured. It
    // exposes only the protocol version + product version, nothing
    // sensitive. We also report whether we have a valid token loaded
    // so a Client misconfiguration ("Host is up but I get 401") is
    // easier to triage.
    let payload = json!({
        "ok": true,
        "product": "fvp",
        "fvp_version": env!("CARGO_PKG_VERSION"),
        "protocol": PROTOCOL_VERSION,
        "auth_configured": !state.token.is_empty(),
    });
    (StatusCode::OK, Json(payload))
}

/// Serve a poster or custom-thumbnail file from the Host's filesystem
/// over HTTP. Clients use this because the Host's `$LOCALAPPDATA\\poster-
/// cache\\<hash>.jpg` path isn't reachable from the Client's machine, and
/// custom-thumb sibling files (`.fvp-thumb.jpg` next to videos) live on
/// network shares the Client may or may not have mounted.
///
/// Security model:
/// - Auth via `?auth=<token>` query param (image tags can't send
///   custom headers; query-param auth on LAN is acceptable here).
/// - Path is constrained to known cache directories AND files under
///   library_files.path (the Client doesn't get to read arbitrary
///   files on the Host). For posters we additionally check the file
///   extension is a known image type.
async fn serve_poster(
    AxumState(state): AxumState<Arc<HostState>>,
    AxumQuery(params): AxumQuery<HashMap<String, String>>,
) -> impl IntoResponse {
    let auth = params.get("auth").map(|s| s.as_str()).unwrap_or("");
    let ro = current_readonly_token();
    if authenticate(auth, &state.token, ro.as_deref()).is_none() {
        crate::log!("library:host", "poster: 401 (bad token)");
        return (StatusCode::UNAUTHORIZED, "bad auth").into_response();
    }
    let Some(path) = params.get("path") else {
        return (StatusCode::BAD_REQUEST, "missing path").into_response();
    };
    // Reject obvious path traversal attempts. Canonicalize is too
    // aggressive on UNC paths (it sometimes fails on still-resolving
    // SMB shares); we settle for a structural check.
    if path.contains("..") || path.is_empty() {
        return (StatusCode::FORBIDDEN, "bad path").into_response();
    }
    // Whitelist (see md_files/library-host-protocol-v1.md, "Path
    // constraints"):
    //   1) The FILE NAME is `<anything>.fvp-thumb.<image ext>`, or
    //   2) the file's parent directory IS the Host's poster-cache dir
    //      ($LOCALAPPDATA\com.fvp.desktop\poster-cache or
    //      <home folder>\poster-cache).
    //   3) A UNC path must be on the `\\server\share` of a watched
    //      folder (or the home folder) — otherwise a Client could make
    //      the Host authenticate (NTLM) to an attacker's SMB server.
    let Some(allowed) = poster_allow_list(&state) else {
        return (StatusCode::SERVICE_UNAVAILABLE, "library busy").into_response();
    };
    if let Err(why) = check_poster_path(path, &allowed) {
        crate::log!("library:host", "poster: 403 \"{path}\": {why}");
        return (StatusCode::FORBIDDEN, "outside cache").into_response();
    }
    // Read the file. Use std::fs::read since posters are small (≤200KB
    // typically). For very large files we'd want streaming, but
    // posters aren't that.
    let bytes = match std::fs::read(path) {
        Ok(b) => b,
        Err(e) => {
            crate::log!(
                "library:host",
                "poster: read \"{path}\" failed: {e}"
            );
            return (StatusCode::NOT_FOUND, "not found").into_response();
        }
    };
    // Lightweight mime detection from extension. Keeps the deps small.
    let mime = match std::path::Path::new(path)
        .extension()
        .and_then(|e| e.to_str())
        .map(|s| s.to_lowercase())
        .as_deref()
    {
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("png") => "image/png",
        Some("webp") => "image/webp",
        Some("gif") => "image/gif",
        _ => "application/octet-stream",
    };
    (
        [
            (header::CONTENT_TYPE, mime),
            // Long cache + ETag-via-mtime via the cacheKey query arg
            // the LibraryPoster appends. The URL changes when the
            // file changes; the body cache lasts forever-ish.
            (header::CACHE_CONTROL, "public, max-age=31536000, immutable"),
        ],
        bytes,
    )
        .into_response()
}

/// What `/v1/poster` may serve, gathered from the Host's settings + DB.
struct PosterAllowList {
    /// Normalised (lowercase, `\` separators, no trailing `\`) poster-cache dirs.
    cache_dirs: Vec<String>,
    /// Lowercase `(server, share)` pairs of watched folders + home folder.
    unc_shares: Vec<(String, String)>,
}

const THUMB_EXTS: &[&str] = &["jpg", "jpeg", "png", "webp", "gif", "bmp", "tif", "tiff"];

fn normalise_dir(p: &str) -> String {
    p.replace('/', "\\").trim_end_matches('\\').to_lowercase()
}

/// `\\server\share\...` (or `//server/share/...`, `\\?\UNC\server\share`)
/// → lowercase `(server, share)`. `None` for non-UNC paths.
/// `Some(Err)` for device paths (`\\?\C:\`, `\\.\pipe\...`) we never serve.
fn unc_server_share(p: &str) -> Option<Result<(String, String), ()>> {
    let s = p.replace('/', "\\");
    let rest = s.strip_prefix("\\\\")?;
    let rest = if let Some(r) = rest.strip_prefix("?\\") {
        match r.get(..4) {
            Some(u) if u.eq_ignore_ascii_case("unc\\") => &r[4..],
            _ => return Some(Err(())),
        }
    } else if rest.starts_with('?') || rest == "." || rest.starts_with(".\\") {
        return Some(Err(()));
    } else {
        rest
    };
    let mut parts = rest.split('\\').filter(|x| !x.is_empty());
    match (parts.next(), parts.next()) {
        (Some(server), Some(share)) => Some(Ok((server.to_lowercase(), share.to_lowercase()))),
        _ => Some(Err(())),
    }
}

fn poster_allow_list(state: &HostState) -> Option<PosterAllowList> {
    use tauri::Manager;
    let mut cache_dirs = Vec::new();
    if let Ok(d) = state.app.path().app_local_data_dir() {
        cache_dirs.push(normalise_dir(&d.join("poster-cache").to_string_lossy()));
    }
    if let Ok(la) = std::env::var("LOCALAPPDATA") {
        let d = std::path::PathBuf::from(la).join("com.fvp.desktop").join("poster-cache");
        cache_dirs.push(normalise_dir(&d.to_string_lossy()));
    }
    let conn = state.db.try_lock_for(std::time::Duration::from_secs(2))?;
    let home: Option<String> = crate::library::db::get_setting(&conn, "home_folder_path")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    let mut roots: Vec<String> = Vec::new();
    if let Ok(mut st) = conn.prepare("SELECT path FROM watched_folders") {
        if let Ok(rows) = st.query_map([], |r| r.get::<_, String>(0)) {
            roots.extend(rows.filter_map(|r| r.ok()));
        }
    }
    drop(conn);
    if let Some(h) = home {
        cache_dirs.push(normalise_dir(
            &std::path::Path::new(&h).join("poster-cache").to_string_lossy(),
        ));
        roots.push(h);
    }
    let unc_shares = roots
        .iter()
        .filter_map(|r| unc_server_share(r).and_then(|x| x.ok()))
        .collect();
    Some(PosterAllowList { cache_dirs, unc_shares })
}

fn check_poster_path(path: &str, allowed: &PosterAllowList) -> Result<(), &'static str> {
    if path.is_empty() || path.contains("..") {
        return Err("traversal / empty");
    }
    let p = std::path::Path::new(path);
    let name = p
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or("no file name")?
        .to_lowercase();
    let is_thumb_name = name
        .rsplit_once(".fvp-thumb.")
        .map(|(stem, ext)| !stem.is_empty() && THUMB_EXTS.contains(&ext))
        .unwrap_or(false);
    let in_cache_dir = p
        .parent()
        .map(|d| {
            let d = normalise_dir(&d.to_string_lossy());
            allowed.cache_dirs.iter().any(|c| *c == d)
        })
        .unwrap_or(false);
    if !is_thumb_name && !in_cache_dir {
        return Err("not a .fvp-thumb file or poster-cache entry");
    }
    match unc_server_share(path) {
        None => Ok(()),
        Some(Err(())) => Err("device / malformed UNC path"),
        Some(Ok(ss)) => {
            if allowed.unc_shares.iter().any(|a| *a == ss) {
                Ok(())
            } else {
                Err("UNC share is not a watched folder")
            }
        }
    }
}

#[cfg(test)]
mod poster_path_tests {
    use super::*;

    fn allow() -> PosterAllowList {
        PosterAllowList {
            cache_dirs: vec![normalise_dir(
                r"C:\Users\x\AppData\Local\com.fvp.desktop\poster-cache",
            )],
            unc_shares: vec![("nas".into(), "jay_movies".into())],
        }
    }

    #[test]
    fn accepts_legit_paths() {
        let a = allow();
        for p in [
            r"\\NAS\Jay_Movies\A\b.fvp-thumb.jpg",
            r"//nas/jay_movies/A/b.fvp-thumb.PNG",
            r"\\?\UNC\NAS\Jay_Movies\A\b.fvp-thumb.webp",
            r"D:\Movies\b.fvp-thumb.jpeg",
            r"C:\Users\x\AppData\Local\com.fvp.desktop\poster-cache\0123abcd.jpg",
        ] {
            assert!(check_poster_path(p, &a).is_ok(), "should accept {p}");
        }
    }

    #[test]
    fn rejects_bad_paths() {
        let a = allow();
        for p in [
            r"C:\Users\x\.ssh\id_rsa",
            r"C:\Users\x\.fvp-thumb.\id_rsa",
            r"C:\Users\x\id_rsa.fvp-thumb.txt",
            r"C:\evil\poster-cache\x.jpg",
            r"C:\Users\x\AppData\Local\com.fvp.desktop\poster-cache\sub\x.jpg",
            r"C:\Users\x\AppData\Local\com.fvp.desktop\poster-cache\..\db.sqlite",
            r"\\attacker\share\b.fvp-thumb.jpg",
            r"\\NAS\other_share\b.fvp-thumb.jpg",
            r"\\?\C:\Movies\b.fvp-thumb.jpg",
            r"\\.\pipe\b.fvp-thumb.jpg",
            "",
        ] {
            assert!(check_poster_path(p, &a).is_err(), "should reject {p}");
        }
    }
}

async fn ipc_dispatch(
    AxumState(state): AxumState<Arc<HostState>>,
    AxumPath(command): AxumPath<String>,
    headers: HeaderMap,
    Json(args): Json<Value>,
) -> impl IntoResponse {
    // Auth — constant-time compare to avoid leaking the token via a
    // timing side-channel. Token misses log at WARN so the Host owner
    // can see repeated unauthorized attempts (could indicate a stale
    // Client OR something more nefarious).
    let provided = headers
        .get("x-fvp-auth")
        .and_then(|v| v.to_str().ok())
        .unwrap_or("");
    let ro = current_readonly_token();
    let Some(access) = authenticate(provided, &state.token, ro.as_deref()) else {
        crate::log!(
            "library:host",
            "ipc {command}: unauthorized (token mismatch; provided_len={})",
            provided.len()
        );
        return (
            StatusCode::UNAUTHORIZED,
            Json(json!({"error":"bad auth token"})),
        )
            .into_response();
    };
    if access == Access::ReadOnly && !readonly_allows(&command) {
        crate::log!("library:host", "ipc {command}: 403 (read-only key)");
        return (
            StatusCode::FORBIDDEN,
            Json(json!({"error": format!("read-only key: '{command}' not allowed")})),
        )
            .into_response();
    }

    let started = std::time::Instant::now();
    let result = match command.as_str() {
        // ── reads ────────────────────────────────────────────────────
        "list_items" => call_list_items(&state.db, args),
        "list_folders" => call_list_folders(&state.db, args),
        "list_collections" => call_list_collections(&state.db, args),
        "list_series" => call_list_series(&state.db, args),
        "get_settings" => call_get_settings(&state.db, args),
        "get_row" => call_get_row(&state.db, args),
        // ── watch / progress ─────────────────────────────────────────
        "mark_watched" => call_mark_watched(&state.db, args),
        "set_watch_progress" => call_set_watch_progress(&state.db, args),
        "reset_progress" => call_reset_progress(&state.db, args),
        "log_open" => call_log_open(&state.db, args),
        // ── identity edits ───────────────────────────────────────────
        "set_tags" => call_set_tags(&state.db, args),
        "set_notes" => call_set_notes(&state.db, args),
        "set_flags" => call_set_flags(&state.db, args),
        "set_family_rating" => call_set_family_rating(&state.db, args),
        "set_manual_metadata" => call_set_manual_metadata(&state.db, args),
        "refresh_metadata" => call_refresh_metadata(&state.db, args),
        // ── collections ──────────────────────────────────────────────
        "create_collection" => call_create_collection(&state.db, args),
        "rename_collection" => call_rename_collection(&state.db, args),
        "delete_collection" => call_delete_collection(&state.db, args),
        "add_to_collection" => call_add_to_collection(&state.db, args),
        "remove_from_collection" => call_remove_from_collection(&state.db, args),
        "reorder_collection" => call_reorder_collection(&state.db, args),
        // ── series ───────────────────────────────────────────────────
        "create_series" => call_create_series(&state.db, args),
        "rename_series" => call_rename_series(&state.db, args),
        "delete_series" => call_delete_series(&state.db, args),
        "add_to_series" => call_add_to_series(&state.db, args),
        "remove_from_series" => call_remove_from_series(&state.db, args),
        "reorder_series" => call_reorder_series(&state.db, args),
        // ── settings ─────────────────────────────────────────────────
        "set_clock_format" => call_set_clock_format(&state.db, args),
        "set_delete_default" => call_set_delete_default(&state.db, args),
        // ── folder management (Host-machine paths) ───────────────────
        "add_folder" => call_add_folder(&state.db, &state.app, args),
        "remove_folder" => call_remove_folder(&state.db, args),
        "set_folder_scan_on_startup" => call_set_folder_scan_on_startup(&state.db, args),
        "rescan_all" => call_rescan_all(args),
        "rescan_folder" => call_rescan_folder(&state.db, args),
        "scan_cancel" => call_scan_cancel(args),
        "scan_throttle" => call_scan_throttle(args),
        // ── scope-level + series-detail edits ────────────────────────
        "set_scope_nff" => call_set_scope_nff(&state.db, args),
        "set_series_has_seasons" => call_set_series_has_seasons(&state.db, args),
        "set_series_item_season" => call_set_series_item_season(&state.db, args),
        "reorder_collection_items" => call_reorder_collection_items(&state.db, args),
        "reorder_series_items" => call_reorder_series_items(&state.db, args),
        // ── library hygiene + per-row ────────────────────────────────
        "clear_drift_warning" => call_clear_drift_warning(&state.db, args),
        "find_file_by_path" => call_find_file_by_path(&state.db, args),
        "refresh_profile_status" => call_refresh_profile_status(&state.db, args),
        "dismiss_suggestion" => call_dismiss_suggestion(&state.db, args),
        // ── heavy assemblers + TMDb + reconciliation ─────────────────
        "apply_tmdb_id" => call_apply_tmdb_id(&state.db, args),
        "remove_files" => call_remove_files(&state.db, args),
        "trash_files" => call_trash_files(&state.db, args),
        "trash_preview" => call_trash_preview(&state.db, args),
        "find_duplicates" => call_find_duplicates(&state.db, args),
        "find_probable_pairs" => call_find_probable_pairs(&state.db, args),
        "analytics" => call_analytics(&state.db, args),
        "roulette_pick" => call_roulette_pick(&state.db, args),
        "suggest_next" => call_suggest_next(&state.db, args),
        "profile_creator_suggest" => call_profile_creator_suggest(&state.db, args),
        "smart_tmdb_search" => call_smart_tmdb_search(&state.db, args),
        "remove_broken_links" => call_remove_broken_links(&state.db, args),
        "set_poster_cache_cap" => call_set_poster_cache_cap(&state.db, args),
        "dismiss_pair" => call_dismiss_pair(&state.db, args),
        "snooze_pair" => call_snooze_pair(&state.db, args),
        "transfer_curation" => call_transfer_curation(&state.db, args),
        "relocate_file" => call_relocate_file(&state.db, args),
        "rename_file" => call_rename_file(&state.db, args),
        "search_by_filename" => call_search_by_filename(&state.db, args),
        "set_custom_thumbnail" => call_set_custom_thumbnail(&state.db, args),
        _ => {
            crate::log!(
                "library:host",
                "ipc {command}: not allow-listed (Phase 2a)"
            );
            return (
                StatusCode::NOT_FOUND,
                Json(json!({
                    "error": format!("command '{command}' is not exposed by this Host \
                                      (Phase 2a allow-list is intentionally small; \
                                      we'll widen it in 2b)")
                })),
            )
                .into_response();
        }
    };

    match result {
        Ok(v) => {
            crate::log!(
                "library:host",
                "ipc {command}: OK in {:?}",
                started.elapsed()
            );
            (StatusCode::OK, Json(v)).into_response()
        }
        Err(e) => {
            crate::log!(
                "library:host",
                "ipc {command}: FAILED in {:?}: {e}",
                started.elapsed()
            );
            (
                StatusCode::INTERNAL_SERVER_ERROR,
                Json(json!({"error":e})),
            )
                .into_response()
        }
    }
}

// ── Dispatcher backends ──────────────────────────────────────────────
// Each `call_*` is the thin glue between the HTTP boundary (untyped
// JSON) and the underlying library logic. We deliberately keep these
// SMALL — the actual implementations live in `library::index`,
// `library::db`, etc., and are shared with the Tauri command path.

fn call_list_items(db: &LibraryDb, _args: Value) -> Result<Value, String> {
    let rows = crate::commands::library::list_items_core(db)?;
    serde_json::to_value(rows).map_err(|e| format!("serialize list_items: {e}"))
}

fn call_list_folders(db: &LibraryDb, _args: Value) -> Result<Value, String> {
    // Mirror the SELECT in library_list_folders. Kept inline because
    // it's tiny; a future refactor can pull it into library::db.
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT id, path, recursive, added_at, scan_on_startup
             FROM watched_folders ORDER BY added_at",
        )
        .map_err(|e| format!("prepare folders: {e}"))?;
    let rows: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "path": r.get::<_, String>(1)?,
                "recursive": r.get::<_, i64>(2)? != 0,
                "added_at": r.get::<_, i64>(3)?,
                "scan_on_startup": r.get::<_, i64>(4)? != 0,
            }))
        })
        .map_err(|e| format!("query folders: {e}"))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(Value::Array(rows))
}

fn call_get_settings(db: &LibraryDb, _args: Value) -> Result<Value, String> {
    // We expose a SUBSET of settings to Clients — specifically NOT
    // the Host's PIN hash or its own networking config. A Client
    // sees: clock_format, delete_default, family_view_allowed/enabled,
    // poster_cache cap+size. Mode/host_address/token are
    // per-install state and never travel over the wire.
    let conn = db.lock();
    let mut h = std::collections::HashMap::<String, String>::new();
    let mut stmt = conn
        .prepare(
            "SELECT key, value FROM library_settings
             WHERE key IN ('family_view_allowed', 'family_view_enabled',
                           'clock_format', 'delete_default')",
        )
        .map_err(|e| format!("prepare: {e}"))?;
    for row in stmt
        .query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
        })
        .map_err(|e| format!("query: {e}"))?
    {
        if let Ok((k, v)) = row {
            h.insert(k, v);
        }
    }
    Ok(json!({
        "clock_format": h.get("clock_format").cloned().unwrap_or_else(|| "12h".into()),
        "delete_default": h.get("delete_default").cloned().unwrap_or_else(|| "remove".into()),
        "family_view_allowed": h.get("family_view_allowed").map(|s| s == "1").unwrap_or(false),
        "family_view_enabled": h.get("family_view_enabled").map(|s| s == "1").unwrap_or(false),
    }))
}

fn call_mark_watched(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = args
        .get("file_id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "missing or non-integer 'file_id'".to_string())?;
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files
         SET watched_at = ?1, watch_progress_ms = NULL
         WHERE id = ?2",
        rusqlite::params![now, file_id],
    )
    .map_err(|e| format!("mark_watched: {e}"))?;
    crate::log!("library:host", "ipc mark_watched: file_id={file_id} ok");
    Ok(json!({"ok": true}))
}

fn call_set_watch_progress(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = args
        .get("file_id")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "missing or non-integer 'file_id'".to_string())?;
    let progress_ms = args
        .get("progress_ms")
        .and_then(|v| v.as_i64())
        .ok_or_else(|| "missing or non-integer 'progress_ms'".to_string())?;
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files
         SET watch_progress_ms = ?1
         WHERE id = ?2",
        rusqlite::params![progress_ms, file_id],
    )
    .map_err(|e| format!("set_watch_progress: {e}"))?;
    Ok(json!({"ok": true}))
}

// ── More dispatcher backends ────────────────────────────────────────

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn arg_i64(args: &Value, key: &str) -> Result<i64, String> {
    args.get(key)
        .and_then(|v| v.as_i64())
        .ok_or_else(|| format!("missing or non-integer '{key}'"))
}
fn arg_str(args: &Value, key: &str) -> Result<String, String> {
    args.get(key)
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
        .ok_or_else(|| format!("missing or non-string '{key}'"))
}
fn arg_opt_i64(args: &Value, key: &str) -> Option<i64> {
    args.get(key).and_then(|v| v.as_i64())
}
fn arg_opt_str(args: &Value, key: &str) -> Option<String> {
    args.get(key).and_then(|v| v.as_str()).map(|s| s.to_string())
}
fn arg_opt_bool(args: &Value, key: &str) -> Option<bool> {
    args.get(key).and_then(|v| v.as_bool())
}
fn arg_str_array(args: &Value, key: &str) -> Result<Vec<String>, String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|a| {
            a.iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect()
        })
        .ok_or_else(|| format!("missing or non-array '{key}'"))
}
fn arg_i64_array(args: &Value, key: &str) -> Result<Vec<i64>, String> {
    args.get(key)
        .and_then(|v| v.as_array())
        .map(|a| a.iter().filter_map(|v| v.as_i64()).collect())
        .ok_or_else(|| format!("missing or non-array '{key}'"))
}

fn call_get_row(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = arg_i64(&args, "file_id")?;
    // Reuse list_items_core then filter. Slightly wasteful for huge
    // libraries on a single-row request, but bulk-load lets us reuse
    // tag/collection/series assembly without duplicating SQL. Phase 2c
    // can promote this to a per-row variant if profiling justifies it.
    let rows = crate::commands::library::list_items_core(db)?;
    let row = rows.into_iter().find(|r| r.file.id == file_id);
    serde_json::to_value(row).map_err(|e| format!("serialize: {e}"))
}

fn call_list_collections(db: &LibraryDb, _args: Value) -> Result<Value, String> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT c.id, c.name, c.created_at,
                    (SELECT COUNT(*) FROM library_collection_items ci WHERE ci.collection_id = c.id),
                    c.non_family_friendly
             FROM library_collections c
             ORDER BY (c.sort_position IS NULL), c.sort_position, c.name COLLATE NOCASE",
        )
        .map_err(|e| format!("prepare: {e}"))?;
    let rows: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "name": r.get::<_, String>(1)?,
                "created_at": r.get::<_, i64>(2)?,
                "item_count": r.get::<_, i64>(3)?,
                "non_family_friendly": r.get::<_, i64>(4)? != 0,
            }))
        })
        .map_err(|e| format!("query: {e}"))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(Value::Array(rows))
}

fn call_list_series(db: &LibraryDb, _args: Value) -> Result<Value, String> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT s.id, s.name, s.has_seasons, s.created_at,
                    (SELECT COUNT(*) FROM library_series_items si WHERE si.series_id = s.id),
                    (SELECT COUNT(*) FROM library_series_items si
                                       JOIN library_files f ON f.identity_id = si.identity_id
                                       WHERE si.series_id = s.id AND f.watched = 1),
                    s.non_family_friendly
             FROM library_series s
             ORDER BY (s.sort_position IS NULL), s.sort_position, s.name COLLATE NOCASE",
        )
        .map_err(|e| format!("prepare: {e}"))?;
    let rows: Vec<Value> = stmt
        .query_map([], |r| {
            Ok(json!({
                "id": r.get::<_, i64>(0)?,
                "name": r.get::<_, String>(1)?,
                "has_seasons": r.get::<_, i64>(2)? != 0,
                "created_at": r.get::<_, i64>(3)?,
                "item_count": r.get::<_, i64>(4)?,
                "watched_count": r.get::<_, i64>(5)?,
                "non_family_friendly": r.get::<_, i64>(6)? != 0,
            }))
        })
        .map_err(|e| format!("query: {e}"))?
        .filter_map(|r| r.ok())
        .collect();
    Ok(Value::Array(rows))
}

fn call_reset_progress(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = arg_i64(&args, "file_id")?;
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files SET watch_progress_ms = NULL, watched_at = NULL, watched = 0 WHERE id = ?1",
        rusqlite::params![file_id],
    ).map_err(|e| format!("reset_progress: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_log_open(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = arg_i64(&args, "file_id")?;
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_watch_log(file_id, started_at, event_type) VALUES (?1, ?2, 'opened')",
        rusqlite::params![file_id, now],
    ).map_err(|e| format!("log_open: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_set_tags(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let tags = arg_str_array(&args, "tags")?;
    let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
    let cleaned: Vec<String> = tags
        .into_iter()
        .filter_map(|t| {
            let trimmed = t.trim();
            if trimmed.is_empty() || trimmed.len() > 32 {
                return None;
            }
            let key = trimmed.to_lowercase();
            if seen.insert(key) {
                Some(trimmed.to_string())
            } else {
                None
            }
        })
        .collect();
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    tx.execute("DELETE FROM library_tags WHERE identity_id = ?1", rusqlite::params![identity_id])
        .map_err(|e| format!("clear tags: {e}"))?;
    for tag in cleaned {
        tx.execute(
            "INSERT INTO library_tags(identity_id, tag) VALUES (?1, ?2)",
            rusqlite::params![identity_id, tag],
        )
        .map_err(|e| format!("insert tag: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_set_notes(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let notes = arg_str(&args, "notes")?;
    let trimmed = notes.chars().take(5000).collect::<String>();
    let stored = if trimmed.is_empty() { None } else { Some(trimmed) };
    let conn = db.lock();
    conn.execute(
        "UPDATE library_identities SET notes = ?1, last_updated_at = ?2 WHERE id = ?3",
        rusqlite::params![stored, now_unix(), identity_id],
    ).map_err(|e| format!("set_notes: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_set_flags(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let now = now_unix();
    let conn = db.lock();
    let pairs: &[(&str, Option<bool>)] = &[
        ("no_profile_necessary", arg_opt_bool(&args, "no_profile_necessary")),
        ("priority_for_profile", arg_opt_bool(&args, "priority_for_profile")),
        ("non_family_friendly", arg_opt_bool(&args, "non_family_friendly")),
        ("is_3d", arg_opt_bool(&args, "is_3d")),
        ("is_extended", arg_opt_bool(&args, "is_extended")),
        ("is_documentary", arg_opt_bool(&args, "is_documentary")),
        ("is_background", arg_opt_bool(&args, "is_background")),
    ];
    for (col, val) in pairs {
        if let Some(v) = val {
            let sql = format!(
                "UPDATE library_identities SET {col} = ?1, last_updated_at = ?2 WHERE id = ?3"
            );
            conn.execute(&sql, rusqlite::params![*v as i64, now, identity_id])
                .map_err(|e| format!("set {col}: {e}"))?;
        }
    }
    Ok(json!({"ok": true}))
}

fn call_set_family_rating(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let rating: Option<i64> = arg_opt_i64(&args, "rating").map(|r| r.clamp(-10, 10));
    let conn = db.lock();
    conn.execute(
        "UPDATE library_identities SET family_rating = ?1, last_updated_at = ?2 WHERE id = ?3",
        rusqlite::params![rating, now_unix(), identity_id],
    ).map_err(|e| format!("set_family_rating: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_set_manual_metadata(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let field = arg_str(&args, "field")?;
    let value = arg_opt_str(&args, "value");
    // Whitelist of allowed manual fields (matches the Tauri command).
    let (col, flag_col) = match field.as_str() {
        "title" => ("movie_title", "manual_title"),
        "year" => ("movie_year", "manual_year"),
        "director" => ("movie_director", "manual_director"),
        "plot" => ("movie_plot", "manual_plot"),
        _ => return Err(format!("set_manual_metadata: unknown field '{field}'")),
    };
    let now = now_unix();
    let conn = db.lock();
    if value.is_some() {
        let sql = format!(
            "UPDATE library_identities SET {col} = ?1, {flag_col} = 1, last_updated_at = ?2 WHERE id = ?3"
        );
        conn.execute(&sql, rusqlite::params![value, now, identity_id])
            .map_err(|e| format!("set {col}: {e}"))?;
    } else {
        let sql = format!(
            "UPDATE library_identities SET {col} = NULL, {flag_col} = 0, last_updated_at = ?1 WHERE id = ?2"
        );
        conn.execute(&sql, rusqlite::params![now, identity_id])
            .map_err(|e| format!("clear {col}: {e}"))?;
    }
    Ok(json!({"ok": true}))
}

fn call_refresh_metadata(_db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    crate::library::enrich::enqueue_force(identity_id);
    Ok(json!({"ok": true}))
}

fn call_create_collection(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let name = arg_str(&args, "name")?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Collection name can't be empty.".into());
    }
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_collections(name, created_at) VALUES (?1, ?2)",
        rusqlite::params![trimmed, now_unix()],
    ).map_err(|e| format!("create: {e}"))?;
    Ok(json!(conn.last_insert_rowid()))
}

fn call_rename_collection(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let collection_id = arg_i64(&args, "collection_id")?;
    let new_name = arg_str(&args, "new_name")?;
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err("Name can't be empty.".into());
    }
    let conn = db.lock();
    conn.execute(
        "UPDATE library_collections SET name = ?1 WHERE id = ?2",
        rusqlite::params![trimmed, collection_id],
    ).map_err(|e| format!("rename: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_delete_collection(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let collection_id = arg_i64(&args, "collection_id")?;
    let conn = db.lock();
    conn.execute(
        "DELETE FROM library_collections WHERE id = ?1",
        rusqlite::params![collection_id],
    ).map_err(|e| format!("delete: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_add_to_collection(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let collection_id = arg_i64(&args, "collection_id")?;
    let identity_ids = arg_i64_array(&args, "identity_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    let max_pos: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), -1) FROM library_collection_items WHERE collection_id = ?1",
            rusqlite::params![collection_id],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    for (i, id) in identity_ids.iter().enumerate() {
        let pos = max_pos + (i as i64) + 1;
        tx.execute(
            "INSERT OR IGNORE INTO library_collection_items(collection_id, identity_id, position) VALUES (?1, ?2, ?3)",
            rusqlite::params![collection_id, id, pos],
        ).map_err(|e| format!("add: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_remove_from_collection(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let collection_id = arg_i64(&args, "collection_id")?;
    let identity_ids = arg_i64_array(&args, "identity_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for id in identity_ids {
        tx.execute(
            "DELETE FROM library_collection_items WHERE collection_id = ?1 AND identity_id = ?2",
            rusqlite::params![collection_id, id],
        ).map_err(|e| format!("remove: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_reorder_collection(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let ordered = arg_i64_array(&args, "ordered_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered.iter().enumerate() {
        tx.execute(
            "UPDATE library_collections SET sort_position = ?1 WHERE id = ?2",
            rusqlite::params![pos as i64, id],
        ).map_err(|e| format!("reorder: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

// Series — same shape as collections, different tables.

fn call_create_series(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let name = arg_str(&args, "name")?;
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Series name can't be empty.".into());
    }
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_series(name, has_seasons, created_at) VALUES (?1, 0, ?2)",
        rusqlite::params![trimmed, now_unix()],
    ).map_err(|e| format!("create: {e}"))?;
    Ok(json!(conn.last_insert_rowid()))
}

fn call_rename_series(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let series_id = arg_i64(&args, "series_id")?;
    let new_name = arg_str(&args, "new_name")?;
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err("Name can't be empty.".into());
    }
    let conn = db.lock();
    conn.execute(
        "UPDATE library_series SET name = ?1 WHERE id = ?2",
        rusqlite::params![trimmed, series_id],
    ).map_err(|e| format!("rename: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_delete_series(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let series_id = arg_i64(&args, "series_id")?;
    let conn = db.lock();
    conn.execute(
        "DELETE FROM library_series WHERE id = ?1",
        rusqlite::params![series_id],
    ).map_err(|e| format!("delete: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_add_to_series(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let series_id = arg_i64(&args, "series_id")?;
    let identity_ids = arg_i64_array(&args, "identity_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    let max_pos: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), -1) FROM library_series_items WHERE series_id = ?1",
            rusqlite::params![series_id],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    for (i, id) in identity_ids.iter().enumerate() {
        let pos = max_pos + (i as i64) + 1;
        tx.execute(
            "INSERT OR IGNORE INTO library_series_items(series_id, identity_id, position) VALUES (?1, ?2, ?3)",
            rusqlite::params![series_id, id, pos],
        ).map_err(|e| format!("add: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_remove_from_series(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let series_id = arg_i64(&args, "series_id")?;
    let identity_ids = arg_i64_array(&args, "identity_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for id in identity_ids {
        tx.execute(
            "DELETE FROM library_series_items WHERE series_id = ?1 AND identity_id = ?2",
            rusqlite::params![series_id, id],
        ).map_err(|e| format!("remove: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_reorder_series(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let ordered = arg_i64_array(&args, "ordered_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered.iter().enumerate() {
        tx.execute(
            "UPDATE library_series SET sort_position = ?1 WHERE id = ?2",
            rusqlite::params![pos as i64, id],
        ).map_err(|e| format!("reorder: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_set_clock_format(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let format = arg_str(&args, "format")?;
    if format != "12h" && format != "24h" {
        return Err("format must be '12h' or '24h'".into());
    }
    let conn = db.lock();
    crate::library::db::set_setting(&conn, "clock_format", &format)?;
    Ok(json!({"ok": true}))
}

fn call_set_delete_default(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let default = arg_str(&args, "default")?;
    if default != "remove" && default != "recycle" {
        return Err("default must be 'remove' or 'recycle'".into());
    }
    let conn = db.lock();
    crate::library::db::set_setting(&conn, "delete_default", &default)?;
    Ok(json!({"ok": true}))
}

// ── Folder management + scan ops ─────────────────────────────────────

fn call_add_folder(
    db: &LibraryDb,
    app: &tauri::AppHandle,
    args: Value,
) -> Result<Value, String> {
    let path = arg_str(&args, "path")?;
    let recursive = arg_opt_bool(&args, "recursive").unwrap_or(true);
    check_lan_unc(&path, &lan_roots(db)?)?;
    if has_parent_component(&path) {
        return Err(format!("Not allowed from another device: {path}"));
    }
    let pb = std::path::PathBuf::from(&path);
    if !pb.is_dir() {
        return Err(format!("Not a folder (from Host's perspective): {path}"));
    }
    let recursive_i: i64 = if recursive { 1 } else { 0 };
    let added_at = now_unix();
    // Reject overlapping recursive watchers (same protection the
    // Tauri command applies).
    {
        let conn = db.lock();
        let mut stmt = conn
            .prepare("SELECT path FROM watched_folders WHERE recursive = 1")
            .map_err(|e| format!("prepare overlap: {e}"))?;
        let existing: Vec<String> = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("query overlap: {e}"))?
            .filter_map(|r| r.ok())
            .collect();
        let new_norm = pb.to_string_lossy().replace('\\', "/").to_lowercase();
        for ex in &existing {
            let ex_norm = ex.replace('\\', "/").to_lowercase();
            if ex_norm == new_norm {
                continue;
            }
            let ex_with_sep = if ex_norm.ends_with('/') {
                ex_norm.clone()
            } else {
                format!("{ex_norm}/")
            };
            if new_norm.starts_with(&ex_with_sep) {
                return Err(format!(
                    "Already watched via \"{ex}\" (recursive)."
                ));
            }
        }
    }
    let folder_id: i64 = {
        let conn = db.lock();
        match conn.query_row(
            "SELECT id FROM watched_folders WHERE path = ?1",
            rusqlite::params![&path],
            |r| r.get::<_, i64>(0),
        ) {
            Ok(id) => id,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                conn.execute(
                    "INSERT INTO watched_folders(path, recursive, added_at, scan_on_startup) VALUES (?1, ?2, ?3, 0)",
                    rusqlite::params![&path, recursive_i, added_at],
                ).map_err(|e| format!("insert: {e}"))?;
                conn.last_insert_rowid()
            }
            Err(e) => return Err(format!("query: {e}")),
        }
    };
    crate::library::orchestrator::on_folder_added(
        folder_id,
        pb,
        recursive,
        app.clone(),
    );
    Ok(json!({
        "id": folder_id,
        "path": path,
        "recursive": recursive,
        "added_at": added_at,
        "scan_on_startup": false,
    }))
}

fn call_remove_folder(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let folder_id = arg_i64(&args, "folder_id")?;
    let delete_items = arg_opt_bool(&args, "delete_items").unwrap_or(false);
    crate::library::orchestrator::remove_watched_folder(db, folder_id, delete_items)?;
    Ok(json!({"ok": true}))
}

fn call_set_folder_scan_on_startup(
    db: &LibraryDb,
    args: Value,
) -> Result<Value, String> {
    let folder_id = arg_i64(&args, "folder_id")?;
    let value = args.get("value").and_then(|v| v.as_bool()).unwrap_or(false);
    let conn = db.lock();
    conn.execute(
        "UPDATE watched_folders SET scan_on_startup = ?1 WHERE id = ?2",
        rusqlite::params![value as i64, folder_id],
    )
    .map_err(|e| format!("set: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_rescan_all(_args: Value) -> Result<Value, String> {
    crate::library::orchestrator::enqueue_scan_all();
    Ok(json!({"ok": true}))
}

fn call_rescan_folder(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let folder_id = arg_i64(&args, "folder_id")?;
    let (path, recursive): (String, i64) = {
        let conn = db.lock();
        conn.query_row(
            "SELECT path, recursive FROM watched_folders WHERE id = ?1",
            rusqlite::params![folder_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| format!("lookup: {e}"))?
    };
    crate::library::orchestrator::enqueue_scan_folder(
        folder_id,
        std::path::PathBuf::from(path),
        recursive != 0,
    );
    Ok(json!({"ok": true}))
}

fn call_scan_cancel(_args: Value) -> Result<Value, String> {
    crate::library::orchestrator::request_scan_cancel();
    Ok(json!({"ok": true}))
}

fn call_scan_throttle(args: Value) -> Result<Value, String> {
    let on = args.get("on").and_then(|v| v.as_bool()).unwrap_or(false);
    crate::library::orchestrator::request_scan_throttle(on);
    Ok(json!({"ok": true}))
}

// ── Scope / series-detail / reorder ──────────────────────────────────

fn call_set_scope_nff(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let kind = arg_str(&args, "kind")?;
    let id = arg_i64(&args, "id")?;
    let non_family_friendly =
        args.get("non_family_friendly").and_then(|v| v.as_bool()).unwrap_or(false);
    let table = match kind.as_str() {
        "collection" => "library_collections",
        "series" => "library_series",
        _ => return Err(format!("unknown scope kind: {kind}")),
    };
    let conn = db.lock();
    conn.execute(
        &format!("UPDATE {table} SET non_family_friendly = ?1 WHERE id = ?2"),
        rusqlite::params![non_family_friendly as i64, id],
    )
    .map_err(|e| format!("set scope nff: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_set_series_has_seasons(
    db: &LibraryDb,
    args: Value,
) -> Result<Value, String> {
    let series_id = arg_i64(&args, "series_id")?;
    let has_seasons =
        args.get("has_seasons").and_then(|v| v.as_bool()).unwrap_or(false);
    let conn = db.lock();
    conn.execute(
        "UPDATE library_series SET has_seasons = ?1 WHERE id = ?2",
        rusqlite::params![has_seasons as i64, series_id],
    )
    .map_err(|e| format!("set has_seasons: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_set_series_item_season(
    db: &LibraryDb,
    args: Value,
) -> Result<Value, String> {
    let series_id = arg_i64(&args, "series_id")?;
    let identity_id = arg_i64(&args, "identity_id")?;
    let season = arg_opt_i64(&args, "season");
    let conn = db.lock();
    conn.execute(
        "UPDATE library_series_items SET season = ?1 WHERE series_id = ?2 AND identity_id = ?3",
        rusqlite::params![season, series_id, identity_id],
    )
    .map_err(|e| format!("set season: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_reorder_collection_items(
    db: &LibraryDb,
    args: Value,
) -> Result<Value, String> {
    let collection_id = arg_i64(&args, "collection_id")?;
    let ordered = arg_i64_array(&args, "ordered_identity_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered.iter().enumerate() {
        tx.execute(
            "UPDATE library_collection_items SET position = ?1 WHERE collection_id = ?2 AND identity_id = ?3",
            rusqlite::params![pos as i64, collection_id, id],
        )
        .map_err(|e| format!("update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_reorder_series_items(
    db: &LibraryDb,
    args: Value,
) -> Result<Value, String> {
    let series_id = arg_i64(&args, "series_id")?;
    let ordered = arg_i64_array(&args, "ordered_identity_ids")?;
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered.iter().enumerate() {
        tx.execute(
            "UPDATE library_series_items SET position = ?1 WHERE series_id = ?2 AND identity_id = ?3",
            rusqlite::params![pos as i64, series_id, id],
        )
        .map_err(|e| format!("update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(json!({"ok": true}))
}

// ── Misc per-row ─────────────────────────────────────────────────────

fn call_clear_drift_warning(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = arg_i64(&args, "file_id")?;
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files SET drift_warning = 0 WHERE id = ?1",
        rusqlite::params![file_id],
    )
    .map_err(|e| format!("clear: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_find_file_by_path(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let path = arg_str(&args, "path")?;
    let conn = db.lock();
    let result = conn.query_row(
        "SELECT id FROM library_files WHERE path = ?1",
        rusqlite::params![path],
        |r| r.get::<_, i64>(0),
    );
    match result {
        Ok(id) => Ok(json!(id)),
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(Value::Null),
        Err(e) => Err(format!("find_file_by_path: {e}")),
    }
}

fn call_refresh_profile_status(
    db: &LibraryDb,
    args: Value,
) -> Result<Value, String> {
    let video_path = arg_str(&args, "video_path")?;
    check_lan_unc(&video_path, &lan_roots(db)?)?;
    crate::library::index::refresh_free_siblings_for_path(db, &video_path)?;
    Ok(json!({"ok": true}))
}

fn call_dismiss_suggestion(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_suggestion_dismissals(identity_id, dismissed_at)
         VALUES (?1, ?2)
         ON CONFLICT(identity_id) DO UPDATE SET dismissed_at = excluded.dismissed_at",
        rusqlite::params![identity_id, now_unix()],
    )
    .map_err(|e| format!("dismiss: {e}"))?;
    Ok(json!({"ok": true}))
}

// ── Heavy assemblers / TMDb / reconciliation ─────────────────────────
//
// Most of these are thin wrappers around `*_core` free functions in
// commands::library that we extracted so both the Tauri command path
// and this HTTP path call the same underlying logic. Direct SQL or
// orchestrator calls stay inline only when the original command had
// no separable core to reuse.

fn call_apply_tmdb_id(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let tmdb_id = arg_i64(&args, "tmdb_id")? as u32;
    crate::commands::library::apply_tmdb_id_core(db, identity_id, tmdb_id)?;
    Ok(json!({"ok": true}))
}

fn call_remove_files(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_ids = arg_i64_array(&args, "file_ids")?;
    let summary = crate::commands::library::remove_files_core(db, file_ids)?;
    serde_json::to_value(summary).map_err(|e| format!("serialize: {e}"))
}

fn call_trash_files(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_ids = arg_i64_array(&args, "file_ids")?;
    check_lan_file_ids(db, &lan_roots(db)?, &file_ids)?;
    let summary = crate::commands::library::trash_files_core(db, file_ids)?;
    serde_json::to_value(summary).map_err(|e| format!("serialize: {e}"))
}

fn call_trash_preview(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_ids = arg_i64_array(&args, "file_ids")?;
    let preview = crate::commands::library::trash_preview_core(db, file_ids)?;
    serde_json::to_value(preview).map_err(|e| format!("serialize: {e}"))
}

fn call_find_duplicates(db: &LibraryDb, _args: Value) -> Result<Value, String> {
    let clusters = crate::commands::library::find_duplicates_core(db)?;
    serde_json::to_value(clusters).map_err(|e| format!("serialize: {e}"))
}

fn call_find_probable_pairs(
    db: &LibraryDb,
    _args: Value,
) -> Result<Value, String> {
    let pairs = crate::commands::library::find_probable_pairs_core(db)?;
    serde_json::to_value(pairs).map_err(|e| format!("serialize: {e}"))
}

fn call_analytics(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let days = arg_i64(&args, "days").unwrap_or(30);
    let tag = arg_opt_str(&args, "tag");
    let start_unix = arg_i64(&args, "start_unix").ok();
    let end_unix = arg_i64(&args, "end_unix").ok();
    let family_view_on = arg_opt_bool(&args, "family_view_on").unwrap_or(false);
    let snap = crate::commands::library::analytics_core(
        db, days, tag, start_unix, end_unix, family_view_on,
    )?;
    serde_json::to_value(snap).map_err(|e| format!("serialize: {e}"))
}

fn call_roulette_pick(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_ids = arg_i64_array(&args, "file_ids").unwrap_or_default();
    let family_view_on =
        args.get("family_view_on").and_then(|v| v.as_bool()).unwrap_or(false);
    let pick = crate::commands::library::roulette_pick_core(db, file_ids, family_view_on)?;
    serde_json::to_value(pick).map_err(|e| format!("serialize: {e}"))
}

fn call_suggest_next(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let family_view_on =
        args.get("family_view_on").and_then(|v| v.as_bool()).unwrap_or(false);
    let pick = crate::commands::library::suggest_next_core(db, family_view_on)?;
    serde_json::to_value(pick).map_err(|e| format!("serialize: {e}"))
}

fn call_profile_creator_suggest(
    db: &LibraryDb,
    args: Value,
) -> Result<Value, String> {
    let family_view_on =
        args.get("family_view_on").and_then(|v| v.as_bool()).unwrap_or(false);
    let pick = crate::commands::library::profile_creator_suggest_core(
        db,
        family_view_on,
    )?;
    serde_json::to_value(pick).map_err(|e| format!("serialize: {e}"))
}

fn call_smart_tmdb_search(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let group_kind = arg_str(&args, "group_kind")?;
    let group_id = arg_i64(&args, "group_id")?;
    let results = crate::commands::library::smart_tmdb_search_core(
        db, group_kind, group_id,
    )?;
    serde_json::to_value(results).map_err(|e| format!("serialize: {e}"))
}

fn call_remove_broken_links(db: &LibraryDb, _args: Value) -> Result<Value, String> {
    // Inline — small and didn't have a separable core. Drops library_files
    // rows whose path no longer exists on disk (from the Host's
    // perspective), plus any orphan identities they leave behind.
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    let candidates: Vec<(i64, String)> = {
        let mut stmt = tx
            .prepare("SELECT id, path FROM library_files")
            .map_err(|e| format!("prepare: {e}"))?;
        let it = stmt
            .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
            .map_err(|e| format!("query: {e}"))?;
        let out: Vec<(i64, String)> = it.filter_map(|r| r.ok()).collect();
        out
    };
    let mut removed: u32 = 0;
    for (id, path) in candidates {
        if !std::path::Path::new(&path).exists() {
            if tx
                .execute("DELETE FROM library_files WHERE id = ?1", rusqlite::params![id])
                .map(|n| n > 0)
                .unwrap_or(false)
            {
                removed += 1;
            }
        }
    }
    let _ = tx.execute(
        "DELETE FROM library_identities WHERE id NOT IN (SELECT DISTINCT identity_id FROM library_files)",
        [],
    );
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    crate::log!("library:host", "remove_broken_links: removed {removed} row(s)");
    Ok(json!(removed))
}

fn call_set_poster_cache_cap(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let cap_bytes = arg_i64(&args, "cap_bytes")?;
    // Re-use the existing helper (it's a small DB write).
    let conn = db.lock();
    crate::library::poster_cache::set_cap_bytes(&conn, cap_bytes as u64)?;
    Ok(json!({"ok": true}))
}

fn call_dismiss_pair(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let fp_a = arg_str(&args, "fingerprint_a")?;
    let fp_b = arg_str(&args, "fingerprint_b")?;
    let conn = db.lock();
    conn.execute(
        "INSERT OR IGNORE INTO library_dismissed_pairs(fingerprint_a, fingerprint_b, dismissed_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![fp_a, fp_b, now_unix()],
    ).map_err(|e| format!("dismiss_pair: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_snooze_pair(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let fp_a = arg_str(&args, "fingerprint_a")?;
    let fp_b = arg_str(&args, "fingerprint_b")?;
    let hours = arg_opt_i64(&args, "hours").unwrap_or(24);
    let until = now_unix() + (hours * 3600);
    let conn = db.lock();
    // Snoozes share the dismissed_pairs table; consumer checks dismissed_at
    // against now to decide whether a snooze has expired.
    conn.execute(
        "INSERT OR REPLACE INTO library_dismissed_pairs(fingerprint_a, fingerprint_b, dismissed_at) VALUES (?1, ?2, ?3)",
        rusqlite::params![fp_a, fp_b, until],
    ).map_err(|e| format!("snooze_pair: {e}"))?;
    Ok(json!({"ok": true}))
}

fn call_transfer_curation(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let from_identity = arg_i64(&args, "from_identity")?;
    let to_identity = arg_i64(&args, "to_identity")?;
    // TransferChecklist is a struct on the Tauri side; deserialize from
    // the JSON arg via serde so the field shape stays in sync.
    let checklist: crate::commands::library::TransferChecklist =
        serde_json::from_value(
            args.get("checklist").cloned().unwrap_or(Value::Null),
        )
        .map_err(|e| format!("parse checklist: {e}"))?;
    crate::commands::library::transfer_curation_core(
        db,
        from_identity,
        to_identity,
        checklist,
    )?;
    Ok(json!({"ok": true}))
}

fn call_relocate_file(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = arg_i64(&args, "file_id")?;
    let new_path = arg_str(&args, "new_path")?;
    // Only a video inside a watched folder: otherwise a LAN caller could
    // point a row at any file and then rename or trash it.
    check_lan_library_path(&new_path, &lan_roots(db)?, false)?;
    let is_video = std::path::Path::new(&new_path)
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(crate::library::index::is_video_extension);
    if !is_video {
        return Err(format!("Not a video file: {new_path}"));
    }
    // Validate new path from the Host's filesystem perspective (the Host
    // is the one that has to read this file).
    if !std::path::Path::new(&new_path).exists() {
        return Err(format!("Path doesn't exist on Host: {new_path}"));
    }
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files SET path = ?1, is_missing = 0 WHERE id = ?2",
        rusqlite::params![new_path, file_id],
    )
    .map_err(|e| format!("relocate: {e}"))?;
    crate::log!(
        "library:host",
        "relocate_file: file_id={file_id} → {new_path}"
    );
    Ok(json!({"ok": true}))
}

fn call_search_by_filename(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let filename = arg_str(&args, "filename")?;
    let results = crate::commands::library::search_by_filename_core(db, filename)?;
    serde_json::to_value(results).map_err(|e| format!("serialize: {e}"))
}

fn call_set_custom_thumbnail(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let identity_id = arg_i64(&args, "identity_id")?;
    let path = arg_opt_str(&args, "path");
    if let Some(p) = path.as_deref() {
        // Source must be an image inside the library or home folder, never
        // an arbitrary file on the Host (it gets copied and served).
        check_lan_library_path(p, &lan_roots(db)?, true)?;
        let is_image = std::path::Path::new(p)
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| THUMB_EXTS.contains(&e.to_lowercase().as_str()));
        if !is_image {
            return Err(format!("Not an image file: {p}"));
        }
    }
    // The path arg, when Some, MUST be readable from the Host's
    // filesystem (NOT the Client's). The Tauri command surface
    // documents this; if a Client passes a Client-local path, the
    // Host returns "Source file not found" which the UI surfaces.
    crate::commands::library::set_custom_thumbnail_core(db, identity_id, path)?;
    Ok(json!({"ok": true}))
}

fn call_rename_file(db: &LibraryDb, args: Value) -> Result<Value, String> {
    let file_id = arg_i64(&args, "file_id")?;
    let new_basename = arg_str(&args, "new_basename")?;
    check_lan_file_ids(db, &lan_roots(db)?, &[file_id])?;
    // Same core as the local `library_rename_file`: `new_basename` is the
    // whole file name (the modal pre-fills it with the extension), and an
    // existing target is refused.
    let new_path = crate::commands::library::rename_file_core(db, file_id, &new_basename)?;
    Ok(json!(new_path))
}

// ── LAN path confinement (audit 2026-12-23 H2/M4) ───────────────────
//
// LAN callers manage the library, not the Host's whole disk. Paths they
// send that the Host will touch must sit inside a watched folder (or the
// home folder where noted), and UNC paths must be on a share the Host
// already uses — touching `\\attacker\x` makes Windows send its login
// hash to that machine.

struct LanRoots {
    /// Normalised watched-folder paths.
    watched: Vec<String>,
    /// Normalised home folder, if set.
    home: Option<String>,
    /// `(server, share)` of every watched folder + the home folder.
    unc_shares: Vec<(String, String)>,
}

fn lan_roots(db: &LibraryDb) -> Result<LanRoots, String> {
    let conn = db.lock();
    let mut watched = Vec::new();
    {
        let mut st = conn
            .prepare("SELECT path FROM watched_folders")
            .map_err(|e| format!("watched folders: {e}"))?;
        let rows = st
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("watched folders: {e}"))?;
        watched.extend(rows.filter_map(|r| r.ok()));
    }
    let home = crate::library::db::get_setting(&conn, "home_folder_path")
        .ok()
        .flatten()
        .filter(|s| !s.trim().is_empty());
    drop(conn);
    let unc_shares = watched
        .iter()
        .chain(home.iter())
        .filter_map(|r| unc_server_share(r).and_then(|x| x.ok()))
        .collect();
    Ok(LanRoots {
        watched: watched.iter().map(|w| normalise_dir(w)).collect(),
        home: home.map(|h| normalise_dir(&h)),
        unc_shares,
    })
}

fn has_parent_component(path: &str) -> bool {
    path.replace('/', "\\").split('\\').any(|c| c == "..")
}

fn under_dir(path: &str, dir: &str) -> bool {
    let n = normalise_dir(path);
    !dir.is_empty() && (n == dir || n.starts_with(&format!("{dir}\\")))
}

/// Refuse device paths and UNC paths on shares the Host doesn't use.
fn check_lan_unc(path: &str, roots: &LanRoots) -> Result<(), String> {
    match unc_server_share(path) {
        None => Ok(()),
        Some(Err(())) => Err(format!("Not allowed from another device: {path}")),
        Some(Ok(ss)) if roots.unc_shares.iter().any(|a| *a == ss) => Ok(()),
        Some(Ok(_)) => Err(format!(
            "That network share isn't one this Host uses. Add it on the Host itself: {path}"
        )),
    }
}

/// `path` must be inside a watched folder (or the home folder when
/// `allow_home`), with no `..`, and on a known share if UNC.
fn check_lan_library_path(path: &str, roots: &LanRoots, allow_home: bool) -> Result<(), String> {
    if path.trim().is_empty() || has_parent_component(path) {
        return Err(format!("Not allowed from another device: {path}"));
    }
    check_lan_unc(path, roots)?;
    let inside = roots.watched.iter().any(|w| under_dir(path, w))
        || (allow_home && roots.home.as_deref().is_some_and(|h| under_dir(path, h)));
    if inside {
        Ok(())
    } else {
        Err(format!("From another device, only files inside the library's folders can be used: {path}"))
    }
}

/// Every row must currently sit inside a watched folder.
fn check_lan_file_ids(db: &LibraryDb, roots: &LanRoots, ids: &[i64]) -> Result<(), String> {
    let conn = db.lock();
    for id in ids {
        let path: Option<String> = conn
            .query_row("SELECT path FROM library_files WHERE id = ?1", rusqlite::params![id], |r| r.get(0))
            .ok();
        if let Some(p) = path {
            if check_lan_library_path(&p, roots, false).is_err() {
                return Err(format!(
                    "That file is outside the library's watched folders, so it can only be changed on the Host: {p}"
                ));
            }
        }
    }
    Ok(())
}

// ── Helpers ──────────────────────────────────────────────────────────

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff: u8 = 0;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

#[cfg(test)]
mod host_readonly_tests {
    use super::*;

    const FULL: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const RO: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    #[test]
    fn full_token_unchanged() {
        assert_eq!(authenticate(FULL, FULL, None), Some(Access::Full));
        assert_eq!(authenticate(FULL, FULL, Some(RO)), Some(Access::Full));
        assert_eq!(authenticate("nope", FULL, Some(RO)), None);
        assert_eq!(authenticate("", FULL, Some(RO)), None);
    }

    #[test]
    fn readonly_token_only_when_enabled() {
        assert_eq!(authenticate(RO, FULL, Some(RO)), Some(Access::ReadOnly));
        // Option off: the old read-only key is not accepted at all.
        assert_eq!(authenticate(RO, FULL, None), None);
        // An empty read-only key never matches an empty header.
        assert_eq!(authenticate("", FULL, Some("")), None);
    }

    #[test]
    fn empty_or_short_stored_token_never_authenticates() {
        // Regression (audit 2026-12-23 H3): a synced DB could set the Host
        // token to "" and an empty header then matched it.
        assert_eq!(authenticate("", "", None), None);
        assert_eq!(authenticate("", "", Some("")), None);
        assert_eq!(authenticate("abc", "abc", None), None);
        assert_eq!(authenticate("abc", FULL, Some("abc")), None);
    }

    #[test]
    fn readonly_off_after_set_none() {
        set_readonly_token(Some(RO.to_string()));
        assert_eq!(current_readonly_token().as_deref(), Some(RO));
        set_readonly_token(None);
        assert_eq!(
            authenticate(RO, FULL, current_readonly_token().as_deref()),
            None
        );
        set_readonly_token(Some(String::new()));
        assert_eq!(current_readonly_token(), None);
    }

    #[test]
    fn readonly_allows_reads_and_playback_tracking() {
        for c in [
            "list_items", "list_folders", "list_collections", "list_series",
            "get_settings", "get_row", "find_file_by_path", "find_duplicates",
            "find_probable_pairs", "analytics", "roulette_pick", "suggest_next",
            "profile_creator_suggest", "smart_tmdb_search", "trash_preview",
            "set_watch_progress", "mark_watched", "reset_progress", "log_open",
            "refresh_profile_status",
        ] {
            assert!(readonly_allows(c), "should allow {c}");
        }
    }

    #[test]
    fn readonly_denies_curation_and_fs() {
        for c in [
            "set_tags", "set_notes", "set_flags", "set_family_rating",
            "set_manual_metadata", "refresh_metadata", "apply_tmdb_id",
            "set_custom_thumbnail", "create_collection", "rename_collection",
            "delete_collection", "add_to_collection", "remove_from_collection",
            "reorder_collection", "reorder_collection_items", "create_series",
            "rename_series", "delete_series", "add_to_series", "remove_from_series",
            "reorder_series", "reorder_series_items", "set_series_has_seasons",
            "set_series_item_season", "set_scope_nff", "set_clock_format",
            "set_delete_default", "set_poster_cache_cap", "add_folder",
            "remove_folder", "set_folder_scan_on_startup", "rescan_all",
            "rescan_folder", "scan_cancel", "scan_throttle", "clear_drift_warning",
            "dismiss_suggestion", "search_by_filename", "remove_files",
            "trash_files", "relocate_file", "rename_file", "remove_broken_links",
            "dismiss_pair", "snooze_pair", "transfer_curation", "unknown_cmd", "",
        ] {
            assert!(!readonly_allows(c), "should deny {c}");
        }
    }
}

#[cfg(test)]
mod lan_path_tests {
    use super::*;

    fn roots() -> LanRoots {
        LanRoots {
            watched: vec![normalise_dir(r"D:\Movies"), normalise_dir(r"\\NAS\Jay_Movies\Films")],
            home: Some(normalise_dir(r"\\NAS\Jay_Movies\FVP")),
            unc_shares: vec![("nas".into(), "jay_movies".into())],
        }
    }

    // Regression (audit 2026-12-23 H2/M4): LAN callers can't reach files
    // outside the library or make the Host contact unknown SMB servers.
    #[test]
    fn library_paths_allowed() {
        let r = roots();
        assert!(check_lan_library_path(r"D:\Movies\a.mkv", &r, false).is_ok());
        assert!(check_lan_library_path(r"d:/movies/sub/a.mkv", &r, false).is_ok());
        assert!(check_lan_library_path(r"\\nas\jay_movies\Films\a.mkv", &r, false).is_ok());
        assert!(check_lan_library_path(r"\\NAS\Jay_Movies\FVP\poster.jpg", &r, true).is_ok());
    }

    #[test]
    fn outside_paths_refused() {
        let r = roots();
        assert!(check_lan_library_path(r"C:\Users\User\Documents\taxes.xlsx", &r, false).is_err());
        assert!(check_lan_library_path(r"D:\MoviesX\a.mkv", &r, false).is_err());
        assert!(check_lan_library_path(r"D:\Movies\..\secret\a.mkv", &r, false).is_err());
        assert!(check_lan_library_path(r"\\NAS\Jay_Movies\FVP\poster.jpg", &r, false).is_err());
        assert!(check_lan_library_path(r"\\attacker\x\a.mkv", &r, false).is_err());
        assert!(check_lan_library_path(r"\\?\C:\Movies\a.mkv", &r, false).is_err());
        assert!(check_lan_library_path("", &r, false).is_err());
    }

    #[test]
    fn unknown_unc_refused_known_allowed() {
        let r = roots();
        assert!(check_lan_unc(r"\\attacker\share", &r).is_err());
        assert!(check_lan_unc(r"//attacker/share/x", &r).is_err());
        assert!(check_lan_unc(r"\\.\pipe\x", &r).is_err());
        assert!(check_lan_unc(r"\\NAS\Jay_Movies\New", &r).is_ok());
        assert!(check_lan_unc(r"E:\New", &r).is_ok());
    }
}
