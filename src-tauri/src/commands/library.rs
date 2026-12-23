//! Tauri command surface for Library Mode.
//!
//! Thin wrappers over `library::*` modules. Folder management +
//! re-scanning go through the orchestrator (which owns the watchers
//! and worker thread); reads come straight off the DB.

use crate::library::host_server::{self, HostServerHandle, DEFAULT_HOST_PORT};
use crate::library::model::{LibraryFile, LibraryIdentity, LibraryRow, ProfileStatus, WatchedFolder};
use crate::library::{orchestrator, suggestions, LibraryDb};
use rand::SeedableRng;
use rusqlite::params;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Mutex as StdMutex;
use std::time::SystemTime;
use tauri::{AppHandle, Emitter, Manager, State};

// ── Host server supervisor ───────────────────────────────────────────
//
// Owns the currently-running HostServerHandle (or None). All
// transitions go through `bring_up` / `tear_down` so we never leak a
// server thread.

#[derive(Default)]
pub struct HostSupervisor {
    inner: StdMutex<Option<HostServerHandle>>,
}

impl HostSupervisor {
    fn is_running(&self) -> bool {
        self.inner.lock().map(|g| g.is_some()).unwrap_or(false)
    }
    fn replace(&self, h: Option<HostServerHandle>) {
        if let Ok(mut g) = self.inner.lock() {
            // Old handle's Drop signals shutdown.
            *g = h;
        }
    }
}

/// Boot-time bring-up: if this install was configured as Host last
/// session, start the server now. Called once during `setup`.
pub fn supervisor_boot(
    db: &LibraryDb,
    supervisor: &HostSupervisor,
    app: &AppHandle,
) {
    let (mode, token, home) = {
        let conn = db.lock();
        (
            crate::library::db::get_setting(&conn, LIBRARY_MODE_KEY)
                .ok()
                .flatten()
                .unwrap_or_else(|| "standalone".to_string()),
            crate::library::db::get_setting(&conn, HOST_AUTH_TOKEN_KEY)
                .ok()
                .flatten(),
            crate::library::db::get_setting(&conn, HOME_FOLDER_PATH_KEY)
                .ok()
                .flatten(),
        )
    };
    if mode != "host" {
        crate::log!(
            "library:host",
            "supervisor_boot: mode={mode}, server NOT started"
        );
        return;
    }
    let Some(tok) = token.filter(|t| t.len() >= crate::library::host_server::MIN_TOKEN_LEN) else {
        crate::log!(
            "library:host",
            "supervisor_boot: mode=host but no usable auth token saved — refusing to start server"
        );
        return;
    };
    bring_up(db, supervisor, &tok, home.as_deref(), app);
}

/// Start the host server and (when a home folder is configured)
/// refresh `host-discovery.json` so Clients can find this Host.
/// Idempotent — if already running, this is a no-op.
fn bring_up(
    db: &LibraryDb,
    supervisor: &HostSupervisor,
    token: &str,
    home: Option<&str>,
    app: &AppHandle,
) {
    if supervisor.is_running() {
        crate::log!("library:host", "bring_up: server already running, no-op");
        return;
    }
    match host_server::start(
        db.clone(),
        token.to_string(),
        DEFAULT_HOST_PORT,
        app.clone(),
    ) {
        Ok(handle) => {
            let addr = handle.addr();
            supervisor.replace(Some(handle));
            // Discovery file write — non-fatal if it fails (the Host
            // still runs; users can also configure Clients manually).
            //
            // The home folder is usually on SMB and the write can be
            // multi-second when the share is slow. Deferring this to
            // a background thread keeps the boot thread on its tight
            // budget. Clients that race the write find the previous
            // discovery file (or none); discovery is eventually
            // consistent.
            if let Some(h) = home {
                let port = addr.port();
                let home_owned = h.to_string();
                crate::library::boot::defer_host_bring_up(move || {
                    let lan = host_server::detect_lan_ip();
                    let pb = std::path::Path::new(&home_owned);
                    if let Err(e) =
                        host_server::write_discovery_file(pb, &lan, port)
                    {
                        crate::log!(
                            "library:host",
                            "bring_up: discovery file write failed: {e}"
                        );
                    }
                });
            } else {
                crate::log!(
                    "library:host",
                    "bring_up: no home folder set — skipping discovery file write \
                     (clients will need the Host URL manually)"
                );
            }
        }
        Err(e) => {
            crate::log!("library:host", "bring_up: server start FAILED: {e}");
        }
    }
}

/// Stop the host server if running. Idempotent.
fn tear_down(supervisor: &HostSupervisor) {
    if !supervisor.is_running() {
        return;
    }
    crate::log!("library:host", "tear_down: shutting down server");
    supervisor.replace(None);
}

fn now_unix() -> i64 {
    SystemTime::now()
        .duration_since(SystemTime::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Add a folder to the library's watch list. Idempotent — if the same path
/// is already watched we return the existing row (so the UI can "add" twice
/// without spawning a duplicate watcher / re-scan).
#[tauri::command(async)]
pub fn library_add_folder(
    db: State<'_, LibraryDb>,
    app: AppHandle,
    path: String,
    recursive: bool,
) -> Result<WatchedFolder, String> {
    crate::log!("library", "add_folder: {path} (recursive={recursive})");
    let pb = PathBuf::from(&path);
    if !pb.is_dir() {
        return Err(format!("Not a folder: {path}"));
    }
    let added_at = now_unix();
    let recursive_i: i64 = if recursive { 1 } else { 0 };

    // Reject paths already covered by an existing recursive watcher.
    // Two watchers on overlapping trees fire on the same fs events and
    // queue redundant scans — that's the multi-rescan storm.
    {
        let conn = db.lock();
        let existing_recursive: Vec<String> = conn
            .prepare("SELECT path FROM watched_folders WHERE recursive = 1")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, String>(0))
                    .and_then(|it| it.collect::<Result<Vec<_>, _>>())
            })
            .unwrap_or_default();
        let new_norm = folder_path_key(&pb.to_string_lossy());
        for existing in &existing_recursive {
            let exist_norm = folder_path_key(existing);
            if exist_norm == new_norm {
                continue; // same path is fine — handled by the upsert below
            }
            // "new is under existing" → reject. Trailing separator on
            // the existing path avoids partial-name matches (Jay_Movies
            // matching Jay_Movies_2).
            let exist_with_sep = if exist_norm.ends_with('/') {
                exist_norm.clone()
            } else {
                format!("{exist_norm}/")
            };
            if new_norm.starts_with(&exist_with_sep) {
                return Err(format!(
                    "Already watched via \"{existing}\" (recursive). \
                     No need to add this subfolder separately."
                ));
            }
        }
    }

    let folder = {
        let conn = db.lock();
        // Same folder spelled differently (D:\Movies vs d:\movies\ on
        // Windows) is the SAME folder — reuse its row instead of adding a
        // second watcher. Case-sensitive on Linux/macOS.
        let key = folder_path_key(&path);
        let existing: Result<WatchedFolder, rusqlite::Error> = conn
            .prepare("SELECT id, path, recursive, added_at, scan_on_startup FROM watched_folders")
            .and_then(|mut stmt| {
                let rows = stmt.query_map([], |r| {
                    Ok(WatchedFolder {
                        id: r.get(0)?,
                        path: r.get(1)?,
                        recursive: r.get::<_, i64>(2)? != 0,
                        added_at: r.get(3)?,
                        scan_on_startup: r.get::<_, i64>(4)? != 0,
                    })
                })?;
                for row in rows {
                    let w = row?;
                    if folder_path_key(&w.path) == key {
                        return Ok(w);
                    }
                }
                Err(rusqlite::Error::QueryReturnedNoRows)
            });
        match existing {
            Ok(existing) => existing,
            Err(rusqlite::Error::QueryReturnedNoRows) => {
                conn.execute(
                    "INSERT INTO watched_folders(path, recursive, added_at, scan_on_startup) VALUES (?1, ?2, ?3, 0)",
                    params![path, recursive_i, added_at],
                )
                .map_err(|e| format!("insert folder: {e}"))?;
                let id = conn.last_insert_rowid();
                WatchedFolder {
                    id,
                    path: path.clone(),
                    recursive,
                    added_at,
                    scan_on_startup: false,
                }
            }
            Err(e) => return Err(format!("query folder: {e}")),
        }
    };

    orchestrator::on_folder_added(folder.id, pb, recursive, app);
    Ok(folder)
}

/// Comparison key for a watched-folder path: `/` separators, no trailing
/// separator; case-folded on Windows only (Linux paths are case-sensitive).
fn folder_path_key(p: &str) -> String {
    let unified = p.replace('\\', "/");
    let trimmed = unified.trim_end_matches('/');
    let trimmed = if trimmed.is_empty() { unified.as_str() } else { trimmed };
    if cfg!(windows) {
        trimmed.to_lowercase()
    } else {
        trimmed.to_string()
    }
}

/// Search every watched folder tree for a file whose final-component
/// matches `filename` (case-insensitive). Returns the absolute paths of
/// every match. Used by the "broken file path" recovery flow: when the
/// user double-clicks a library entry whose path no longer exists, we
/// scan the watched folders to see if the file just moved.
///
/// Best-effort: this enumerates the SAME way the indexer does — only
/// recognized video extensions, recursive when the folder is configured
/// recursive. Bounded by a 5000-file cap so a misconfigured root
/// (whole-drive watch) can't hang the UI.
#[tauri::command(async)]
pub fn library_search_by_filename(
    db: State<'_, LibraryDb>,
    filename: String,
) -> Result<Vec<String>, String> {
    search_by_filename_core(&db, filename)
}

pub fn search_by_filename_core(
    db: &LibraryDb,
    filename: String,
) -> Result<Vec<String>, String> {
    crate::log!("library", "search_by_filename: \"{filename}\"");
    let needle = filename.to_lowercase();
    let folders: Vec<(String, bool)> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare("SELECT path, recursive FROM watched_folders")
            .map_err(|e| format!("prepare: {e}"))?;
        stmt.query_map([], |r| {
            Ok((r.get::<_, String>(0)?, r.get::<_, i64>(1)? != 0))
        })
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .map_err(|e| format!("query: {e}"))?
    };
    let mut hits: Vec<String> = Vec::new();
    const HARD_CAP: usize = 5000;
    for (root_str, recursive) in folders {
        let root = std::path::Path::new(&root_str);
        if !root.exists() {
            continue;
        }
        for candidate in crate::library::index::enumerate_videos(root, recursive, 6) {
            if hits.len() >= HARD_CAP {
                break;
            }
            let cand_name = candidate
                .file_name()
                .and_then(|n| n.to_str())
                .map(|s| s.to_lowercase())
                .unwrap_or_default();
            if cand_name == needle {
                if let Some(s) = candidate.to_str() {
                    hits.push(s.to_string());
                }
            }
        }
        if hits.len() >= HARD_CAP {
            break;
        }
    }
    crate::log!("library", "search_by_filename: \"{filename}\" → {} hit(s)", hits.len());
    Ok(hits)
}

/// Rewrite a library file's path. Used by the "found it after a move"
/// recovery: when the user picks (or auto-detects) the new location of
/// a broken file, update the DB row in place so all existing identity /
/// tag / series links survive. Clears `is_missing` and `missing_since`.
#[tauri::command(async)]
pub fn library_relocate_file(
    db: State<'_, LibraryDb>,
    file_id: i64,
    new_path: String,
) -> Result<(), String> {
    crate::log!("library", "relocate_file id={file_id} → {new_path}");
    let pb = std::path::Path::new(&new_path);
    if !pb.exists() {
        return Err(format!("New path does not exist: {new_path}"));
    }
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files
            SET path = ?1, is_missing = 0, missing_since = NULL
            WHERE id = ?2",
        params![new_path, file_id],
    )
    .map_err(|e| format!("relocate: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_remove_folder(
    db: State<'_, LibraryDb>,
    folder_id: i64,
    delete_items: bool,
) -> Result<(), String> {
    crate::log!(
        "library",
        "remove_folder id={folder_id} delete_items={delete_items}"
    );
    orchestrator::remove_watched_folder(&db, folder_id, delete_items)
}

#[tauri::command(async)]
pub fn library_list_folders(db: State<'_, LibraryDb>) -> Result<Vec<WatchedFolder>, String> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT id, path, recursive, added_at, scan_on_startup
             FROM watched_folders ORDER BY added_at",
        )
        .map_err(|e| format!("prepare: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(WatchedFolder {
                id: r.get(0)?,
                path: r.get(1)?,
                recursive: r.get::<_, i64>(2)? != 0,
                added_at: r.get(3)?,
                scan_on_startup: r.get::<_, i64>(4)? != 0,
            })
        })
        .map_err(|e| format!("query: {e}"))?;
    let mut out = Vec::new();
    for f in rows {
        out.push(f.map_err(|e| format!("row: {e}"))?);
    }
    Ok(out)
}

#[tauri::command(async)]
pub fn library_set_folder_scan_on_startup(
    db: State<'_, LibraryDb>,
    folder_id: i64,
    value: bool,
) -> Result<(), String> {
    crate::log!(
        "library",
        "set_folder_scan_on_startup id={folder_id} value={value}"
    );
    let conn = db.lock();
    conn.execute(
        "UPDATE watched_folders SET scan_on_startup = ?1 WHERE id = ?2",
        params![value as i64, folder_id],
    )
    .map_err(|e| format!("set scan_on_startup: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_rescan_all() -> Result<(), String> {
    crate::log!("library", "rescan_all queued");
    // User-driven Rescan counts as activity even if it finds nothing —
    // the user is paying attention to this folder right now, so the
    // cadence should snap back to Hot.
    orchestrator::mark_activity_external("user invoked Rescan all");
    orchestrator::enqueue_scan_all();
    Ok(())
}

#[tauri::command(async)]
pub fn library_scan_cancel() -> Result<(), String> {
    crate::log!("library", "scan cancel requested");
    orchestrator::request_scan_cancel();
    Ok(())
}

#[tauri::command(async)]
pub fn library_scan_throttle(on: bool) -> Result<(), String> {
    crate::log!("library", "scan throttle = {on}");
    orchestrator::request_scan_throttle(on);
    Ok(())
}

#[tauri::command(async)]
pub fn library_rescan_folder(
    db: State<'_, LibraryDb>,
    folder_id: i64,
) -> Result<(), String> {
    let conn = db.lock();
    let (path, recursive): (String, i64) = conn
        .query_row(
            "SELECT path, recursive FROM watched_folders WHERE id = ?1",
            params![folder_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| format!("folder lookup: {e}"))?;
    drop(conn);
    orchestrator::mark_activity_external("user invoked Rescan folder");
    orchestrator::enqueue_scan_folder(folder_id, PathBuf::from(path), recursive != 0);
    Ok(())
}

/// Main UI feed — joins file + identity into one flat row per file.
///
/// Profile status comes from `library_files.has_free_sibling` (cached at
/// scan time + maintained by the post-save hook). Pre-cache versions of
/// this command did per-row `fs::read_dir` calls on the parent directory;
/// on a network drive that was 6+ seconds per refresh and totally froze
/// the UI. With the cache, list_items is a single SQL query + in-memory
/// joins (microseconds even for thousands of rows).
#[tauri::command(async)]
pub fn library_list_items(db: State<'_, LibraryDb>) -> Result<Vec<LibraryRow>, String> {
    list_items_core(&db)
}

/// Core of list_items — callable from the HTTP host server too.
/// Returns the fully-assembled rows (file + identity + tags +
/// collections + series + profile status) the UI consumes directly.
pub fn list_items_core(db: &LibraryDb) -> Result<Vec<LibraryRow>, String> {
    let started = std::time::Instant::now();
    crate::log!("library", "list_items: begin");
    let rows = crate::library::index::list_files_with_identity(db)?;
    let conn = db.lock();
    crate::log!(
        "library",
        "list_items: {} rows joined from DB in {:?}",
        rows.len(),
        started.elapsed()
    );
    let joins_started = std::time::Instant::now();
    let tags_by_identity = load_all_tags(&conn)?;
    let collections_by_identity = load_all_collection_memberships(&conn)?;
    let series_by_identity = load_all_series_memberships(&conn)?;
    crate::log!(
        "library",
        "list_items: bulk-loaded tags/collections/series in {:?}",
        joins_started.elapsed()
    );
    let mut out = Vec::with_capacity(rows.len());
    for (file, identity) in rows {
        let tags = tags_by_identity
            .get(&identity.id)
            .cloned()
            .unwrap_or_default();
        let collections = collections_by_identity
            .get(&identity.id)
            .cloned()
            .unwrap_or_default();
        let series = series_by_identity.get(&identity.id).cloned();
        let profile_status =
            profile_status_from_row(&file, identity.no_profile_necessary);
        out.push(LibraryRow { file, identity, tags, profile_status, collections, series });
    }
    crate::log!(
        "library",
        "list_items: returning {} rows in {:?} total",
        out.len(),
        started.elapsed()
    );
    Ok(out)
}

/// Trigger a manual refresh of has_free_sibling across one watched
/// folder. The orchestrator runs this at the tail of every scan, but
/// the frontend can also call it on demand (e.g., after the user saves
/// a .free in Creator and wants the icon to flip without a full rescan).
#[tauri::command(async)]
pub fn library_refresh_profile_status(
    db: State<'_, LibraryDb>,
    video_path: String,
) -> Result<(), String> {
    crate::log!("library", "refresh_profile_status for {video_path}");
    crate::library::index::refresh_free_siblings_for_path(&db, &video_path)
}

/// Bulk-load every tag in the library, grouped by identity_id. One
/// query instead of one-per-row. Result preserves alphabetical order
/// per identity (matches the per-identity ORDER BY in load_tags_for).
fn load_all_tags(
    conn: &rusqlite::Connection,
) -> Result<HashMap<i64, Vec<String>>, String> {
    let mut stmt = conn
        .prepare("SELECT identity_id, tag FROM library_tags ORDER BY identity_id, tag")
        .map_err(|e| format!("prepare all tags: {e}"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| format!("query all tags: {e}"))?;
    let mut out: HashMap<i64, Vec<String>> = HashMap::new();
    for r in rows {
        let (id, tag) = r.map_err(|e| format!("tag row: {e}"))?;
        out.entry(id).or_default().push(tag);
    }
    Ok(out)
}

fn load_all_collection_memberships(
    conn: &rusqlite::Connection,
) -> Result<HashMap<i64, Vec<crate::library::model::CollectionMembership>>, String> {
    use crate::library::model::CollectionMembership;
    let mut stmt = conn
        .prepare(
            "SELECT ci.identity_id, c.id, c.name, ci.position
             FROM library_collection_items ci
             JOIN library_collections c ON c.id = ci.collection_id
             ORDER BY ci.identity_id, c.name COLLATE NOCASE",
        )
        .map_err(|e| format!("prepare all collections: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                CollectionMembership {
                    collection_id: r.get(1)?,
                    collection_name: r.get(2)?,
                    position: r.get(3)?,
                },
            ))
        })
        .map_err(|e| format!("query all collections: {e}"))?;
    let mut out: HashMap<i64, Vec<CollectionMembership>> = HashMap::new();
    for r in rows {
        let (id, mem) = r.map_err(|e| format!("collection row: {e}"))?;
        out.entry(id).or_default().push(mem);
    }
    Ok(out)
}

fn load_all_series_memberships(
    conn: &rusqlite::Connection,
) -> Result<HashMap<i64, crate::library::model::SeriesMembership>, String> {
    use crate::library::model::SeriesMembership;
    let mut stmt = conn
        .prepare(
            "SELECT si.identity_id, s.id, s.name, s.has_seasons, si.season, si.position
             FROM library_series_items si
             JOIN library_series s ON s.id = si.series_id",
        )
        .map_err(|e| format!("prepare all series: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                SeriesMembership {
                    series_id: r.get(1)?,
                    series_name: r.get(2)?,
                    has_seasons: r.get::<_, i64>(3)? != 0,
                    season: r.get(4)?,
                    position: r.get(5)?,
                },
            ))
        })
        .map_err(|e| format!("query all series: {e}"))?;
    let mut out: HashMap<i64, SeriesMembership> = HashMap::new();
    for r in rows {
        let (id, mem) = r.map_err(|e| format!("series row: {e}"))?;
        // First-write-wins for the LIMIT-1 semantics the single-row
        // helper had — if an identity is in two series, the first one
        // encountered wins. Matches load_series_for's LIMIT 1 behavior.
        out.entry(id).or_insert(mem);
    }
    Ok(out)
}

fn load_tags_for(conn: &rusqlite::Connection, identity_id: i64) -> Result<Vec<String>, String> {
    let mut stmt = conn
        .prepare("SELECT tag FROM library_tags WHERE identity_id = ?1 ORDER BY tag")
        .map_err(|e| format!("prepare tags: {e}"))?;
    let rows = stmt
        .query_map(params![identity_id], |r| r.get::<_, String>(0))
        .map_err(|e| format!("query tags: {e}"))?;
    let mut out = Vec::new();
    for t in rows {
        out.push(t.map_err(|e| format!("tag row: {e}"))?);
    }
    Ok(out)
}

fn load_collections_for(
    conn: &rusqlite::Connection,
    identity_id: i64,
) -> Result<Vec<crate::library::model::CollectionMembership>, String> {
    use crate::library::model::CollectionMembership;
    let mut stmt = conn
        .prepare(
            "SELECT c.id, c.name, ci.position
             FROM library_collection_items ci
             JOIN library_collections c ON c.id = ci.collection_id
             WHERE ci.identity_id = ?1
             ORDER BY c.name COLLATE NOCASE",
        )
        .map_err(|e| format!("prepare collections: {e}"))?;
    let rows = stmt
        .query_map(params![identity_id], |r| {
            Ok(CollectionMembership {
                collection_id: r.get(0)?,
                collection_name: r.get(1)?,
                position: r.get(2)?,
            })
        })
        .map_err(|e| format!("query collections: {e}"))?;
    let mut out = Vec::new();
    for c in rows {
        out.push(c.map_err(|e| format!("collection row: {e}"))?);
    }
    Ok(out)
}

fn load_series_for(
    conn: &rusqlite::Connection,
    identity_id: i64,
) -> Result<Option<crate::library::model::SeriesMembership>, String> {
    use crate::library::model::SeriesMembership;
    conn.query_row(
        "SELECT s.id, s.name, s.has_seasons, si.season, si.position
         FROM library_series_items si
         JOIN library_series s ON s.id = si.series_id
         WHERE si.identity_id = ?1
         LIMIT 1",
        params![identity_id],
        |r| {
            Ok(SeriesMembership {
                series_id: r.get(0)?,
                series_name: r.get(1)?,
                has_seasons: r.get::<_, i64>(2)? != 0,
                season: r.get(3)?,
                position: r.get(4)?,
            })
        },
    )
    .map(Some)
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        other => Err(format!("query series: {other}")),
    })
}

/// Derive ProfileStatus from a fully-hydrated LibraryFile row using the
/// cached `has_free_sibling` column. Replaces the old
/// `compute_profile_status` which did an `fs::read_dir` on every call —
/// disastrous on network shares.
fn profile_status_from_row(file: &LibraryFile, no_profile_necessary: bool) -> ProfileStatus {
    if no_profile_necessary {
        return ProfileStatus::NoProfileNecessary;
    }
    match file.has_free_sibling {
        Some(true) => ProfileStatus::HasProfile,
        Some(false) => ProfileStatus::Missing,
        // Legacy NULL — will fill in on next scan. Treat as Missing.
        None => ProfileStatus::Missing,
    }
}

/// Fetch a single row by file id. Used by the right-hand details panel.
#[tauri::command(async)]
pub fn library_get_row(
    db: State<'_, LibraryDb>,
    file_id: i64,
) -> Result<Option<LibraryRow>, String> {
    get_row_core(&db, file_id)
}

pub fn get_row_core(
    db: &LibraryDb,
    file_id: i64,
) -> Result<Option<LibraryRow>, String> {
    let conn = db.lock();
    let result = conn.query_row(
        "SELECT
            f.id, f.path, f.watched_folder_id, f.identity_id,
            f.size_bytes, f.modified_unix, f.resolution, f.codec,
            f.is_missing, f.watch_progress_ms, f.last_watched_at,
            f.watched, f.added_at, f.drift_warning,
            i.id, i.cheap_fingerprint, i.strong_fingerprint, i.duration_ms,
            i.tmdb_id, i.movie_title, i.movie_year, i.movie_director,
            i.movie_plot, i.movie_stars_json, i.genres_json,
            i.mpaa_rating, i.imdb_id, i.imdb_rating,
            i.poster_url, i.poster_local_path,
            i.custom_thumbnail_path, i.notes, i.family_rating,
            i.non_family_friendly, i.priority_for_profile,
            i.no_profile_necessary,
            i.manual_title, i.manual_year, i.manual_thumbnail,
            i.manual_director, i.manual_plot,
            i.first_seen_at, i.last_updated_at,
            f.has_free_sibling,
            i.maps_filtered_tier, i.maps_filtered_summary,
            i.maps_unfiltered_tier, i.maps_unfiltered_summary,
            f.has_subtitle,
            i.is_3d,
            i.is_extended,
            i.is_documentary,
            f.profile_complete,
            i.is_background
         FROM library_files f
         JOIN library_identities i ON i.id = f.identity_id
         WHERE f.id = ?1",
        params![file_id],
        |r| Ok(row_from(r)),
    );
    match result {
        Ok((file, identity)) => {
            let tags = load_tags_for(&conn, identity.id)?;
            let collections = load_collections_for(&conn, identity.id)?;
            let series = load_series_for(&conn, identity.id)?;
            let profile_status = profile_status_from_row(&file, identity.no_profile_necessary);
            Ok(Some(LibraryRow { file, identity, tags, profile_status, collections, series }))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(format!("query row: {e}")),
    }
}

/// Read a cached poster's bytes off disk. Frontend renders via blob URL
/// so we don't need an `asset://` scope carveout.
#[tauri::command(async)]
pub fn library_get_poster_bytes(path: String) -> Result<Vec<u8>, String> {
    let p = std::path::Path::new(&path);
    if !p.exists() {
        return Err("poster file missing".into());
    }
    std::fs::read(p).map_err(|e| format!("read poster: {e}"))
}

/// Force a TMDb refresh on one identity. Respects `manual_*` flags.
#[tauri::command(async)]
pub fn library_refresh_metadata(identity_id: i64) -> Result<(), String> {
    crate::log!("library", "refresh_metadata id={identity_id} (force-enqueued)");
    crate::library::enrich::enqueue_force(identity_id);
    Ok(())
}

/// Set the user-facing toggles on an identity (no_profile_necessary,
/// priority_for_profile, non_family_friendly). One command for all three
/// so the frontend doesn't need a separate IPC per toggle. Pass null to
/// leave a flag unchanged.
#[tauri::command(async)]
pub fn library_set_flags(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    no_profile_necessary: Option<bool>,
    priority_for_profile: Option<bool>,
    non_family_friendly: Option<bool>,
    is_3d: Option<bool>,
    is_extended: Option<bool>,
    is_documentary: Option<bool>,
    is_background: Option<bool>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "set_flags id={identity_id} no_profile_necessary={:?} priority_for_profile={:?} non_family_friendly={:?} is_3d={:?} is_extended={:?} is_documentary={:?} is_background={:?}",
        no_profile_necessary, priority_for_profile, non_family_friendly, is_3d, is_extended, is_documentary, is_background
    );
    let now = now_unix();
    let conn = db.lock();
    if let Some(v) = no_profile_necessary {
        conn.execute(
            "UPDATE library_identities SET no_profile_necessary = ?1, last_updated_at = ?2 WHERE id = ?3",
            params![v as i64, now, identity_id],
        ).map_err(|e| format!("set no_profile_necessary: {e}"))?;
    }
    if let Some(v) = priority_for_profile {
        conn.execute(
            "UPDATE library_identities SET priority_for_profile = ?1, last_updated_at = ?2 WHERE id = ?3",
            params![v as i64, now, identity_id],
        ).map_err(|e| format!("set priority_for_profile: {e}"))?;
    }
    if let Some(v) = non_family_friendly {
        conn.execute(
            "UPDATE library_identities SET non_family_friendly = ?1, last_updated_at = ?2 WHERE id = ?3",
            params![v as i64, now, identity_id],
        ).map_err(|e| format!("set non_family_friendly: {e}"))?;
    }
    if let Some(v) = is_3d {
        conn.execute(
            "UPDATE library_identities SET is_3d = ?1, last_updated_at = ?2 WHERE id = ?3",
            params![v as i64, now, identity_id],
        ).map_err(|e| format!("set is_3d: {e}"))?;
    }
    if let Some(v) = is_extended {
        conn.execute(
            "UPDATE library_identities SET is_extended = ?1, last_updated_at = ?2 WHERE id = ?3",
            params![v as i64, now, identity_id],
        ).map_err(|e| format!("set is_extended: {e}"))?;
    }
    if let Some(v) = is_documentary {
        conn.execute(
            "UPDATE library_identities SET is_documentary = ?1, last_updated_at = ?2 WHERE id = ?3",
            params![v as i64, now, identity_id],
        ).map_err(|e| format!("set is_documentary: {e}"))?;
    }
    if let Some(v) = is_background {
        conn.execute(
            "UPDATE library_identities SET is_background = ?1, last_updated_at = ?2 WHERE id = ?3",
            params![v as i64, now, identity_id],
        ).map_err(|e| format!("set is_background: {e}"))?;
    }
    Ok(())
}

/// Replace the tag set for an identity. The frontend computes the new
/// list (add/remove etc.); the backend just replaces what's there in a
/// single transaction. Tag strings are sanitized to ≤32 chars, trimmed,
/// and deduplicated case-insensitively (preserving first-seen casing).
#[tauri::command(async)]
pub fn library_set_tags(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    tags: Vec<String>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "set_tags id={identity_id} count={}",
        tags.len()
    );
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
    tx.execute("DELETE FROM library_tags WHERE identity_id = ?1", params![identity_id])
        .map_err(|e| format!("clear tags: {e}"))?;
    for tag in cleaned {
        tx.execute(
            "INSERT INTO library_tags(identity_id, tag) VALUES (?1, ?2)",
            params![identity_id, tag],
        )
        .map_err(|e| format!("insert tag: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit tags: {e}"))?;
    Ok(())
}

/// Set the freeform notes field on an identity. Pass an empty string to
/// clear. Capped at 5000 chars to keep the row tractable in the UI.
#[tauri::command(async)]
pub fn library_set_notes(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    notes: String,
) -> Result<(), String> {
    let trimmed = notes.chars().take(5000).collect::<String>();
    let stored = if trimmed.is_empty() { None } else { Some(trimmed) };
    crate::log!(
        "library",
        "set_notes id={identity_id} len={}",
        stored.as_deref().map(|s| s.len()).unwrap_or(0)
    );
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "UPDATE library_identities SET notes = ?1, last_updated_at = ?2 WHERE id = ?3",
        params![stored, now, identity_id],
    )
    .map_err(|e| format!("set notes: {e}"))?;
    Ok(())
}

/// Set the family rating on an identity (−10 to +10). Pass null to clear.
#[tauri::command(async)]
pub fn library_set_family_rating(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    rating: Option<i64>,
) -> Result<(), String> {
    let clamped = rating.map(|r| r.clamp(-10, 10));
    crate::log!(
        "library",
        "set_family_rating id={identity_id} → {clamped:?}"
    );
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "UPDATE library_identities SET family_rating = ?1, last_updated_at = ?2 WHERE id = ?3",
        params![clamped, now, identity_id],
    )
    .map_err(|e| format!("set family rating: {e}"))?;
    Ok(())
}

/// Manually edit a metadata field on an identity. Setting `value` also
/// flips the corresponding `manual_<field>` flag so auto-enrichment will
/// leave the field alone on subsequent passes. Pass null to clear
/// BOTH the value AND the manual flag (re-allow auto-fetch).
#[tauri::command(async)]
pub fn library_set_manual_metadata(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    field: String,
    value: Option<String>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "set_manual_metadata id={identity_id} field={field} value={}",
        if value.is_some() { "<set>" } else { "<cleared>" }
    );
    let column = match field.as_str() {
        "title" => ("movie_title", "manual_title"),
        "year" => ("movie_year", "manual_year"),
        "director" => ("movie_director", "manual_director"),
        "plot" => ("movie_plot", "manual_plot"),
        "thumbnail" => ("custom_thumbnail_path", "manual_thumbnail"),
        "genres" => ("genres_json", "manual_genres"),
        "stars" => ("movie_stars_json", "manual_stars"),
        _ => return Err(format!("unknown manual field: {field}")),
    };
    let now = now_unix();
    let conn = db.lock();
    if value.is_some() {
        // For year: parse to i64. For genres/stars: client sends a
        // comma-separated string; convert to JSON-array text. Other
        // fields store as-is.
        if field == "year" {
            let y: Option<i64> = value.as_deref().and_then(|s| s.parse().ok());
            conn.execute(
                &format!(
                    "UPDATE library_identities SET {} = ?1, {} = 1, last_updated_at = ?2 WHERE id = ?3",
                    column.0, column.1
                ),
                params![y, now, identity_id],
            )
            .map_err(|e| format!("set {field}: {e}"))?;
        } else if field == "genres" || field == "stars" {
            let items: Vec<String> = value
                .as_deref()
                .map(|s| {
                    s.split(',')
                        .map(|t| t.trim().to_string())
                        .filter(|t| !t.is_empty())
                        .collect()
                })
                .unwrap_or_default();
            let json = serde_json::to_string(&items)
                .map_err(|e| format!("encode {field} array: {e}"))?;
            conn.execute(
                &format!(
                    "UPDATE library_identities SET {} = ?1, {} = 1, last_updated_at = ?2 WHERE id = ?3",
                    column.0, column.1
                ),
                params![json, now, identity_id],
            )
            .map_err(|e| format!("set {field}: {e}"))?;
        } else {
            conn.execute(
                &format!(
                    "UPDATE library_identities SET {} = ?1, {} = 1, last_updated_at = ?2 WHERE id = ?3",
                    column.0, column.1
                ),
                params![value, now, identity_id],
            )
            .map_err(|e| format!("set {field}: {e}"))?;
        }
    } else {
        // Clear both value and manual flag → re-enables auto-enrich.
        conn.execute(
            &format!(
                "UPDATE library_identities SET {} = NULL, {} = 0, last_updated_at = ?1 WHERE id = ?2",
                column.0, column.1
            ),
            params![now, identity_id],
        )
        .map_err(|e| format!("clear {field}: {e}"))?;
    }
    Ok(())
}

// ── Collections + Series CRUD ──────────────────────────────────────

#[derive(serde::Serialize)]
pub struct CollectionRow {
    pub id: i64,
    pub name: String,
    pub created_at: i64,
    pub item_count: i64,
    /// True when the user explicitly flagged the whole collection
    /// non-family-friendly. Family Mode also hides collections whose
    /// member set is ENTIRELY NFF — that derivation happens client-
    /// side because the per-member NFF flags live on identities.
    pub non_family_friendly: bool,
}

#[derive(serde::Serialize)]
pub struct SeriesRow {
    pub id: i64,
    pub name: String,
    pub has_seasons: bool,
    pub created_at: i64,
    pub item_count: i64,
    /// How many items in this series are flagged watched. Drives the
    /// "Watched / In progress / Unwatched" progress indicator in the
    /// sidebar per directive.
    pub watched_count: i64,
    /// Same as CollectionRow's field — see above.
    pub non_family_friendly: bool,
}

#[tauri::command(async)]
pub fn library_list_collections(
    db: State<'_, LibraryDb>,
) -> Result<Vec<CollectionRow>, String> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT c.id, c.name, c.created_at,
                    (SELECT COUNT(*) FROM library_collection_items ci WHERE ci.collection_id = c.id),
                    c.non_family_friendly
             FROM library_collections c
             -- sort_position first (drag-reorder via library_reorder_collection),
             -- with NULL-positions sorted last so legacy rows stay alphabetical
             -- until the user reorders them once.
             ORDER BY (c.sort_position IS NULL), c.sort_position, c.name COLLATE NOCASE",
        )
        .map_err(|e| format!("prepare collections: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(CollectionRow {
                id: r.get(0)?,
                name: r.get(1)?,
                created_at: r.get(2)?,
                item_count: r.get(3)?,
                non_family_friendly: r.get::<_, i64>(4)? != 0,
            })
        })
        .map_err(|e| format!("query collections: {e}"))?;
    let mut out = Vec::new();
    for c in rows {
        out.push(c.map_err(|e| format!("collection row: {e}"))?);
    }
    Ok(out)
}

#[tauri::command(async)]
pub fn library_create_collection(
    db: State<'_, LibraryDb>,
    name: String,
) -> Result<i64, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Collection name can't be empty.".into());
    }
    crate::log!("library", "create_collection: \"{trimmed}\"");
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_collections(name, created_at) VALUES (?1, ?2)",
        params![trimmed, now],
    )
    .map_err(|e| format!("create collection: {e}"))?;
    Ok(conn.last_insert_rowid())
}

#[tauri::command(async)]
pub fn library_rename_collection(
    db: State<'_, LibraryDb>,
    collection_id: i64,
    new_name: String,
) -> Result<(), String> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err("Name can't be empty.".into());
    }
    crate::log!(
        "library",
        "rename_collection id={collection_id} → \"{trimmed}\""
    );
    let conn = db.lock();
    conn.execute(
        "UPDATE library_collections SET name = ?1 WHERE id = ?2",
        params![trimmed, collection_id],
    )
    .map_err(|e| format!("rename collection: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_delete_collection(
    db: State<'_, LibraryDb>,
    collection_id: i64,
) -> Result<(), String> {
    crate::log!("library", "delete_collection id={collection_id}");
    let conn = db.lock();
    conn.execute(
        "DELETE FROM library_collections WHERE id = ?1",
        params![collection_id],
    )
    .map_err(|e| format!("delete collection: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_add_to_collection(
    db: State<'_, LibraryDb>,
    collection_id: i64,
    identity_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "add_to_collection collection_id={collection_id} adding {} identities",
        identity_ids.len()
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    let max_pos: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), -1) FROM library_collection_items WHERE collection_id = ?1",
            params![collection_id],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    for (i, id) in identity_ids.iter().enumerate() {
        // First item in an empty collection gets position 0 (MAX = -1
        // via COALESCE), so +i+1 = 0. New items appended to an existing
        // collection start one past the current MAX.
        let pos = max_pos + (i as i64) + 1;
        tx.execute(
            "INSERT OR IGNORE INTO library_collection_items(collection_id, identity_id, position)
             VALUES (?1, ?2, ?3)",
            params![collection_id, id, pos],
        )
        .map_err(|e| format!("add to collection: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit add: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_remove_from_collection(
    db: State<'_, LibraryDb>,
    collection_id: i64,
    identity_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "remove_from_collection collection_id={collection_id} removing {} identities",
        identity_ids.len()
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for id in identity_ids {
        tx.execute(
            "DELETE FROM library_collection_items
             WHERE collection_id = ?1 AND identity_id = ?2",
            params![collection_id, id],
        )
        .map_err(|e| format!("remove from collection: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit remove: {e}"))?;
    Ok(())
}

// Series follow the same shape — just a different table set.
#[tauri::command(async)]
pub fn library_list_series(db: State<'_, LibraryDb>) -> Result<Vec<SeriesRow>, String> {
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
        .map_err(|e| format!("prepare series: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok(SeriesRow {
                id: r.get(0)?,
                name: r.get(1)?,
                has_seasons: r.get::<_, i64>(2)? != 0,
                created_at: r.get(3)?,
                item_count: r.get(4)?,
                watched_count: r.get(5)?,
                non_family_friendly: r.get::<_, i64>(6)? != 0,
            })
        })
        .map_err(|e| format!("query series: {e}"))?;
    let mut out = Vec::new();
    for s in rows {
        out.push(s.map_err(|e| format!("series row: {e}"))?);
    }
    Ok(out)
}

#[tauri::command(async)]
pub fn library_create_series(
    db: State<'_, LibraryDb>,
    name: String,
    has_seasons: bool,
) -> Result<i64, String> {
    let trimmed = name.trim();
    if trimmed.is_empty() {
        return Err("Series name can't be empty.".into());
    }
    crate::log!(
        "library",
        "create_series: \"{trimmed}\" (has_seasons={has_seasons})"
    );
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_series(name, has_seasons, created_at) VALUES (?1, ?2, ?3)",
        params![trimmed, has_seasons as i64, now],
    )
    .map_err(|e| format!("create series: {e}"))?;
    Ok(conn.last_insert_rowid())
}

#[tauri::command(async)]
pub fn library_rename_series(
    db: State<'_, LibraryDb>,
    series_id: i64,
    new_name: String,
) -> Result<(), String> {
    let trimmed = new_name.trim();
    if trimmed.is_empty() {
        return Err("Name can't be empty.".into());
    }
    crate::log!("library", "rename_series id={series_id} → \"{trimmed}\"");
    let conn = db.lock();
    conn.execute(
        "UPDATE library_series SET name = ?1 WHERE id = ?2",
        params![trimmed, series_id],
    )
    .map_err(|e| format!("rename series: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_delete_series(
    db: State<'_, LibraryDb>,
    series_id: i64,
) -> Result<(), String> {
    crate::log!("library", "delete_series id={series_id}");
    let conn = db.lock();
    conn.execute(
        "DELETE FROM library_series WHERE id = ?1",
        params![series_id],
    )
    .map_err(|e| format!("delete series: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_add_to_series(
    db: State<'_, LibraryDb>,
    series_id: i64,
    identity_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "add_to_series series_id={series_id} adding {} identities: {:?}",
        identity_ids.len(),
        identity_ids
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    let max_pos: i64 = tx
        .query_row(
            "SELECT COALESCE(MAX(position), -1) FROM library_series_items WHERE series_id = ?1",
            params![series_id],
            |r| r.get(0),
        )
        .unwrap_or(-1);
    for (i, id) in identity_ids.iter().enumerate() {
        // First-ever item gets position 0 (MAX is -1 by COALESCE when
        // empty). When the series already has N items, the new ones
        // start at N. Display layer adds +1 for 1-based labels.
        let pos = max_pos + (i as i64) + 1;
        tx.execute(
            "INSERT OR IGNORE INTO library_series_items(series_id, identity_id, position)
             VALUES (?1, ?2, ?3)",
            params![series_id, id, pos],
        )
        .map_err(|e| format!("add to series: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit add series: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_remove_from_series(
    db: State<'_, LibraryDb>,
    series_id: i64,
    identity_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "remove_from_series series_id={series_id} removing {} identities",
        identity_ids.len()
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for id in identity_ids {
        tx.execute(
            "DELETE FROM library_series_items
             WHERE series_id = ?1 AND identity_id = ?2",
            params![series_id, id],
        )
        .map_err(|e| format!("remove from series: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit remove series: {e}"))?;
    Ok(())
}

// ── Delete + trash + log + reorder ─────────────────────────────────

#[derive(serde::Deserialize)]
pub struct DeleteResult {
    pub removed: u32,
    pub trashed: u32,
    pub failed: Vec<String>,
}

#[derive(serde::Serialize)]
pub struct DeleteSummary {
    pub removed: u32,
    pub trashed: u32,
    pub failed: Vec<String>,
    /// Paths deleted PERMANENTLY instead of recycled (network shares have
    /// no recycle bin). Lets the UI say so. Empty for remove-only.
    #[serde(default)]
    pub permanently_deleted: Vec<String>,
}

/// Remove a set of files from the library DB only. Their on-disk
/// presence is untouched. Per directive: this is the "Remove from
/// Library" Delete-key default.
///
/// Identities that become orphan (no files left pointing to them) are
/// cleaned up so curation rows don't pile up.
#[tauri::command(async)]
pub fn library_remove_files(
    db: State<'_, LibraryDb>,
    file_ids: Vec<i64>,
) -> Result<DeleteSummary, String> {
    remove_files_core(&db, file_ids)
}

pub fn remove_files_core(
    db: &LibraryDb,
    file_ids: Vec<i64>,
) -> Result<DeleteSummary, String> {
    crate::log!(
        "library",
        "remove_files: removing {} file row(s) from DB",
        file_ids.len()
    );
    let mut summary = DeleteSummary {
        removed: 0,
        trashed: 0,
        failed: Vec::new(),
        permanently_deleted: Vec::new(),
    };
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for id in &file_ids {
        // Look up identity + path for richer logging — when the
        // delete fails it's almost always because the row isn't in
        // library_files anymore (a rescan reaped it, or the user
        // already deleted it via another path). Logging the lookup
        // result tells us which.
        let lookup: Option<(i64, String)> = tx
            .query_row(
                "SELECT identity_id, path FROM library_files WHERE id = ?1",
                params![id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .ok();
        match tx.execute("DELETE FROM library_files WHERE id = ?1", params![id]) {
            Ok(n) if n > 0 => {
                summary.removed += 1;
                if let Some((identity_id, path)) = lookup {
                    crate::log!(
                        "library",
                        "remove_files: deleted row file_id={id} identity_id={identity_id} path=\"{path}\""
                    );
                }
            }
            Ok(_) => {
                crate::log!(
                    "library",
                    "remove_files: FAILED file_id={id} — not in library (already deleted? rescan reaped it?)"
                );
                summary.failed.push(format!("file {id} not in library"));
            }
            Err(e) => {
                crate::log!("library", "remove_files: FAILED file_id={id}: {e}");
                summary.failed.push(format!("file {id}: {e}"));
            }
        }
    }
    // Drop orphan identities so their tags / collection memberships /
    // series memberships are cleaned up too (FK cascade handles those).
    let orphans = tx
        .execute(
            "DELETE FROM library_identities
             WHERE id NOT IN (SELECT DISTINCT identity_id FROM library_files)",
            [],
        )
        .unwrap_or(0);
    if orphans > 0 {
        crate::log!(
            "library",
            "remove_files: cleaned up {orphans} orphan identit(ies) (cascade dropped their tags/series/collection links)"
        );
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(summary)
}

/// Move a set of files to the OS recycle bin AND remove them from the
/// library DB. Per directive: "Send to recycle bin" — explicit,
/// confirmed, undoable, never the default. `trash` crate handles the
/// per-OS specifics (SHFileOperation on Windows, NSWorkspace on Mac,
/// XDG trash spec on Linux).
/// True for UNC paths like `\\server\share\file.mp4` or
/// `\\?\UNC\server\share\file.mp4` (extended-length UNC form). These
/// can't be sent to the Recycle Bin on Windows — the shell APIs
/// require a per-volume `$RECYCLE.BIN` which doesn't exist on SMB.
/// Mapped network drive letters (DRIVE_REMOTE) count too: they're SMB
/// underneath and have no recycle bin either.
fn is_unc_or_network_path(path: &str) -> bool {
    path.starts_with("//") || crate::net_share::is_network_path(path)
}

/// True when sending `path` to the trash would actually delete it for good
/// (network share: no recycle bin). Drives the pre-confirm warning.
pub fn trash_is_permanent(path: &str) -> bool {
    is_unc_or_network_path(path)
}

#[derive(serde::Serialize)]
pub struct TrashPreview {
    /// Paths that "Send to Recycle Bin" would delete PERMANENTLY.
    pub permanent_paths: Vec<String>,
}

/// Pre-confirm preview for the delete modal: which of these files can't go
/// to the Recycle Bin (network share / mapped network drive). Read-only;
/// never touches the disk (drive type is a local lookup).
#[tauri::command(async)]
pub fn library_trash_preview(
    db: State<'_, LibraryDb>,
    file_ids: Vec<i64>,
) -> Result<TrashPreview, String> {
    trash_preview_core(&db, file_ids)
}

pub fn trash_preview_core(db: &LibraryDb, file_ids: Vec<i64>) -> Result<TrashPreview, String> {
    let paths: Vec<String> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare("SELECT path FROM library_files WHERE id = ?1")
            .map_err(|e| format!("prepare: {e}"))?;
        file_ids
            .iter()
            .filter_map(|id| stmt.query_row(params![id], |r| r.get::<_, String>(0)).ok())
            .collect()
    };
    Ok(TrashPreview {
        permanent_paths: paths.into_iter().filter(|p| trash_is_permanent(p)).collect(),
    })
}

/// What we can say about a library file's presence on disk.
#[derive(Debug, PartialEq, Eq)]
enum DiskPresence {
    Present,
    /// Its folder is reachable and the file isn't in it.
    Gone,
    /// Share / drive offline, folder missing, or permission error: we
    /// can't tell, so the library row must NOT be dropped.
    Unknown(String),
}

fn disk_presence(path: &str) -> DiskPresence {
    if !crate::net_share::reachable(path) {
        return DiskPresence::Unknown("network drive not reachable".into());
    }
    match std::fs::symlink_metadata(path) {
        Ok(_) => DiskPresence::Present,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {
            // "Not found" is also what a vanished drive letter / unmounted
            // share / deleted folder reports. Only trust it when the
            // parent directory itself is there.
            match std::path::Path::new(path).parent().map(std::fs::metadata) {
                Some(Ok(md)) if md.is_dir() => DiskPresence::Gone,
                Some(Ok(_)) => DiskPresence::Unknown("parent is not a folder".into()),
                Some(Err(pe)) => DiskPresence::Unknown(format!("folder not reachable: {pe}")),
                None => DiskPresence::Unknown("no parent folder".into()),
            }
        }
        Err(e) => DiskPresence::Unknown(e.to_string()),
    }
}

#[tauri::command(async)]
pub fn library_trash_files(
    db: State<'_, LibraryDb>,
    file_ids: Vec<i64>,
) -> Result<DeleteSummary, String> {
    trash_files_core(&db, file_ids)
}

pub fn trash_files_core(
    db: &LibraryDb,
    file_ids: Vec<i64>,
) -> Result<DeleteSummary, String> {
    crate::log!(
        "library",
        "trash_files: moving {} file(s) to recycle bin + removing from DB",
        file_ids.len()
    );
    // Resolve paths up front so we can drop the lock during trash I/O.
    let paths: Vec<(i64, String)> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare("SELECT id, path FROM library_files WHERE id = ?1")
            .map_err(|e| format!("prepare: {e}"))?;
        let mut out = Vec::new();
        for id in &file_ids {
            if let Ok(p) = stmt.query_row(params![id], |r| r.get::<_, String>(1)) {
                out.push((*id, p));
            }
        }
        out
    };

    let mut summary = DeleteSummary {
        removed: 0,
        trashed: 0,
        failed: Vec::new(),
        permanently_deleted: Vec::new(),
    };
    let mut to_remove: Vec<i64> = Vec::new();
    for (id, path) in &paths {
        // Already absent on disk → user's intent ("get rid of this") is
        // satisfied; just drop the library row. Pre-check is necessary
        // because the trash crate's error mapping for "missing" is
        // inconsistent across OS / shell versions. But "absent" must be
        // DEFINITE: an offline NAS / unplugged drive / permission error
        // also fails exists(), and dropping the row there would lose the
        // curation (tags, notes, art) of a file that's still fine.
        match disk_presence(path) {
            DiskPresence::Present => {}
            DiskPresence::Gone => {
                crate::log!(
                    "library",
                    "trash_files: {path} already absent on disk — silently removing row"
                );
                summary.trashed += 1;
                to_remove.push(*id);
                continue;
            }
            DiskPresence::Unknown(why) => {
                crate::log!("library", "trash_files: REFUSED {path}: can't reach it ({why})");
                summary.failed.push(format!(
                    "{path}: can't reach this file right now ({why}). Nothing was deleted; it stays in the library."
                ));
                continue;
            }
        }
        // UNC / network-share paths can't be sent to the Recycle Bin
        // at all on Windows. The OS shell returns "Class not registered"
        // (0x80070002) because the per-volume `$RECYCLE.BIN` infra
        // doesn't exist on remote SMB. Only option here is a permanent
        // delete via std::fs. The user already confirmed they want the
        // file gone; the alternative (refuse and leave it alone) is
        // worse than the loss of an undo. Log clearly so the difference
        // is auditable.
        if is_unc_or_network_path(path) {
            match std::fs::remove_file(path) {
                Ok(()) => {
                    crate::log!(
                        "library",
                        "trash_files: {path} permanently deleted (network share / mapped network drive — no recycle bin)"
                    );
                    summary.trashed += 1;
                    summary.permanently_deleted.push(path.clone());
                    to_remove.push(*id);
                }
                Err(e) => {
                    if e.kind() == std::io::ErrorKind::NotFound {
                        // Race: vanished between exists() and remove.
                        crate::log!(
                            "library",
                            "trash_files: {path} vanished during permanent delete — silently removing row"
                        );
                        summary.trashed += 1;
                        to_remove.push(*id);
                    } else {
                        crate::log!(
                            "library",
                            "trash_files: FAILED permanent delete {path}: {e}"
                        );
                        summary.failed.push(format!("{path}: {e}"));
                    }
                }
            }
            continue;
        }
        match trash::delete(path) {
            Ok(()) => {
                summary.trashed += 1;
                to_remove.push(*id);
                crate::log!("library", "trash_files: trashed {path}");
            }
            Err(e) => {
                if disk_presence(path) == DiskPresence::Gone {
                    crate::log!(
                        "library",
                        "trash_files: {path} disappeared during trash (race) — silently removing row"
                    );
                    summary.trashed += 1;
                    to_remove.push(*id);
                } else {
                    crate::log!(
                        "library",
                        "trash_files: FAILED to trash {path}: {e}"
                    );
                    summary.failed.push(format!("{path}: {e}"));
                }
            }
        }
    }
    if !to_remove.is_empty() {
        let inner = remove_files_core(db, to_remove)?;
        summary.removed = inner.removed;
        for f in inner.failed {
            summary.failed.push(f);
        }
    }
    Ok(summary)
}

/// Log a play event in the watch log. Called by the frontend when a
/// file is opened in Player Mode (independent of watch progress, which
/// is also tracked). Per directive's "opened history" — parents can see
/// what was accessed even if it wasn't ultimately watched.
#[tauri::command(async)]
pub fn library_log_open(
    db: State<'_, LibraryDb>,
    file_id: i64,
) -> Result<(), String> {
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_watch_log(file_id, started_at, event_type) VALUES (?1, ?2, 'opened')",
        params![file_id, now],
    )
    .map_err(|e| format!("log open: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_reorder_collection(
    db: State<'_, LibraryDb>,
    ordered_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "reorder_collection: {} ids in new order",
        ordered_ids.len()
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered_ids.iter().enumerate() {
        tx.execute(
            "UPDATE library_collections SET sort_position = ?1 WHERE id = ?2",
            params![pos as i64, id],
        )
        .map_err(|e| format!("update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_reorder_series(
    db: State<'_, LibraryDb>,
    ordered_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "reorder_series: {} ids in new order",
        ordered_ids.len()
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered_ids.iter().enumerate() {
        tx.execute(
            "UPDATE library_series SET sort_position = ?1 WHERE id = ?2",
            params![pos as i64, id],
        )
        .map_err(|e| format!("update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

/// Reorder items WITHIN a collection. The `ordered_identity_ids` is the
/// full new ordering of that collection's members (caller computes it
/// after a drag-drop). Updates each row's position to match its array
/// index. Identities not in the array are left at their existing
/// position (they shouldn't be touched by a partial reorder).
#[tauri::command(async)]
pub fn library_reorder_collection_items(
    db: State<'_, LibraryDb>,
    collection_id: i64,
    ordered_identity_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "reorder_collection_items collection_id={collection_id} count={}",
        ordered_identity_ids.len()
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered_identity_ids.iter().enumerate() {
        tx.execute(
            "UPDATE library_collection_items SET position = ?1
             WHERE collection_id = ?2 AND identity_id = ?3",
            params![pos as i64, collection_id, id],
        )
        .map_err(|e| format!("update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_reorder_series_items(
    db: State<'_, LibraryDb>,
    series_id: i64,
    ordered_identity_ids: Vec<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "reorder_series_items series_id={series_id} count={}",
        ordered_identity_ids.len()
    );
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    for (pos, id) in ordered_identity_ids.iter().enumerate() {
        tx.execute(
            "UPDATE library_series_items SET position = ?1
             WHERE series_id = ?2 AND identity_id = ?3",
            params![pos as i64, series_id, id],
        )
        .map_err(|e| format!("update: {e}"))?;
    }
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_set_series_has_seasons(
    db: State<'_, LibraryDb>,
    series_id: i64,
    has_seasons: bool,
) -> Result<(), String> {
    crate::log!(
        "library",
        "set_series_has_seasons series_id={series_id} → {has_seasons}"
    );
    let conn = db.lock();
    conn.execute(
        "UPDATE library_series SET has_seasons = ?1 WHERE id = ?2",
        params![has_seasons as i64, series_id],
    )
    .map_err(|e| format!("set has_seasons: {e}"))?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_set_series_item_season(
    db: State<'_, LibraryDb>,
    series_id: i64,
    identity_id: i64,
    season: Option<i64>,
) -> Result<(), String> {
    crate::log!(
        "library",
        "set_series_item_season series_id={series_id} identity_id={identity_id} → {season:?}"
    );
    let conn = db.lock();
    conn.execute(
        "UPDATE library_series_items SET season = ?1
         WHERE series_id = ?2 AND identity_id = ?3",
        params![season, series_id, identity_id],
    )
    .map_err(|e| format!("set season: {e}"))?;
    Ok(())
}

// ── Smart TMDb search (collection / series donor-assisted) ──────────

#[derive(serde::Serialize)]
pub struct SmartTmdbCandidate {
    pub identity_id: i64,
    pub current_title: String,
    pub proposed_tmdb_id: u32,
    pub proposed_title: String,
    pub proposed_year: Option<u32>,
    pub proposed_poster_url: Option<String>,
}

/// Smart TMDb search across a collection or series. Idea: when one
/// member has been successfully TMDb-matched, the user has demonstrated
/// the title-naming pattern that works for this group. Try a small set
/// of common title-cleanups on every UN-matched member and surface
/// proposed matches as a review list.
///
/// Cleanup patterns tried per title (each one searched against TMDb):
///   - the raw parsed title
///   - leading numeric prefix stripped ("01 ", "1. ", "01. ")
///   - leading episode marker stripped ("S01E03 ", "E03 ", "1x03 ")
///   - both — leading-number AND episode-marker stripped
///
/// Caller must have at least one already-matched member in the group;
/// returns Err if not, as a gentle reminder to fix one manually first.
///
/// Returns one SmartTmdbCandidate per unmatched member with a TMDb
/// hit. Members with no hit at all are omitted; the frontend then shows
/// the user what was found, lets them check/uncheck, and bulk-applies.
#[tauri::command(async)]
pub fn library_smart_tmdb_search(
    db: State<'_, LibraryDb>,
    group_kind: String,
    group_id: i64,
) -> Result<Vec<SmartTmdbCandidate>, String> {
    smart_tmdb_search_core(&db, group_kind, group_id)
}

pub fn smart_tmdb_search_core(
    db: &LibraryDb,
    group_kind: String,
    group_id: i64,
) -> Result<Vec<SmartTmdbCandidate>, String> {
    crate::log!(
        "library:smart-tmdb",
        "begin: group_kind={group_kind} group_id={group_id}"
    );
    let started = std::time::Instant::now();

    // Pull all identities in the group via JOIN.
    let sql = if group_kind == "collection" {
        "SELECT i.id, i.tmdb_id, i.movie_title, i.movie_year
         FROM library_identities i
         JOIN library_collection_items ci ON ci.identity_id = i.id
         WHERE ci.collection_id = ?1"
    } else if group_kind == "series" {
        "SELECT i.id, i.tmdb_id, i.movie_title, i.movie_year
         FROM library_identities i
         JOIN library_series_items si ON si.identity_id = i.id
         WHERE si.series_id = ?1"
    } else {
        return Err("group_kind must be 'collection' or 'series'".into());
    };

    struct Member {
        id: i64,
        tmdb_id: Option<i64>,
        title: Option<String>,
        year: Option<i64>,
    }
    let members: Vec<Member> = {
        let conn = db.lock();
        let mut stmt = conn.prepare(sql).map_err(|e| format!("prepare members: {e}"))?;
        let rows = stmt
            .query_map(params![group_id], |r| {
                Ok(Member {
                    id: r.get(0)?,
                    tmdb_id: r.get(1)?,
                    title: r.get(2)?,
                    year: r.get(3)?,
                })
            })
            .map_err(|e| format!("query members: {e}"))?;
        rows.filter_map(|x| x.ok()).collect()
    };
    if members.is_empty() {
        return Err("Group has no members.".into());
    }

    // Require at least one matched donor — otherwise we'd run the
    // brute-force cleanup on a cold group and probably attach wrong
    // matches everywhere.
    let donor_count = members.iter().filter(|m| m.tmdb_id.is_some()).count();
    if donor_count == 0 {
        return Err(
            "Match at least one member manually first (via Replace metadata from TMDb…). \
             Smart search uses that as a hint to find the rest."
                .into(),
        );
    }
    crate::log!(
        "library:smart-tmdb",
        "group has {} members, {} already matched (donors)",
        members.len(),
        donor_count
    );

    let mut out: Vec<SmartTmdbCandidate> = Vec::new();
    for m in members.iter().filter(|m| m.tmdb_id.is_none()) {
        let Some(raw_title) = m.title.as_deref() else { continue };
        let year_u32 = m.year.and_then(|y| u32::try_from(y).ok());
        let cleanups = candidate_titles(raw_title);
        crate::log!(
            "library:smart-tmdb",
            "id={} trying {} cleanup(s) of \"{}\"",
            m.id,
            cleanups.len(),
            raw_title
        );
        for clean in &cleanups {
            let results = match crate::tmdb::search_with_year(clean, year_u32) {
                Ok(r) => r,
                Err(_) => continue,
            };
            // Year-match preference, otherwise first.
            let pick = year_u32
                .and_then(|y| {
                    results.iter().find(|r| r.release_year == Some(y)).cloned()
                })
                .or_else(|| results.first().cloned());
            if let Some(p) = pick {
                crate::log!(
                    "library:smart-tmdb",
                    "id={} matched via \"{}\" → tmdb:{} \"{}\"",
                    m.id, clean, p.tmdb_id, p.title
                );
                out.push(SmartTmdbCandidate {
                    identity_id: m.id,
                    current_title: raw_title.to_string(),
                    proposed_tmdb_id: p.tmdb_id,
                    proposed_title: p.title,
                    proposed_year: p.release_year,
                    proposed_poster_url: p.poster_url,
                });
                break;
            }
        }
    }
    crate::log!(
        "library:smart-tmdb",
        "DONE in {:?}: {} candidate(s) proposed",
        started.elapsed(),
        out.len()
    );
    Ok(out)
}

/// Try a small set of common title cleanups so the search engine has
/// multiple shots at finding a match for noisy filenames.
fn candidate_titles(raw: &str) -> Vec<String> {
    let trimmed = raw.trim();
    let mut out: Vec<String> = Vec::new();
    out.push(trimmed.to_string());

    // Strip leading numeric prefix: "01 ", "1. ", "01. ", "  3 - "
    let leading_num_stripped: String = strip_leading_number(trimmed);
    if leading_num_stripped != trimmed && !leading_num_stripped.is_empty() {
        out.push(leading_num_stripped.clone());
    }

    // Strip leading episode marker: "S01E03 ", "S01.E03", "E03 ", "1x03 "
    let ep_stripped = strip_leading_episode(trimmed);
    if ep_stripped != trimmed && !ep_stripped.is_empty() {
        out.push(ep_stripped.clone());
    }

    // Both: number THEN episode marker, in case both prefixes are present.
    let both = strip_leading_episode(&leading_num_stripped);
    if both != leading_num_stripped && !both.is_empty() {
        out.push(both);
    }

    out
}

fn strip_leading_number(s: &str) -> String {
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() && bytes[i].is_ascii_digit() {
        i += 1;
    }
    if i == 0 {
        return s.to_string();
    }
    // Allow a trailing separator: '.', '-', ')', space.
    let mut j = i;
    while j < bytes.len()
        && matches!(bytes[j], b'.' | b'-' | b')' | b' ' | b'_' | b':')
    {
        j += 1;
    }
    if j == i {
        // Pure number with no separator — leave it.
        return s.to_string();
    }
    s[j..].trim().to_string()
}

fn strip_leading_episode(s: &str) -> String {
    // Episode-marker patterns we recognize at the start. Each match
    // returns the stripped tail or the original.
    let lower = s.to_lowercase();
    // S01E03, s1e3, S01.E03
    let chars: Vec<char> = lower.chars().collect();
    let starts_with_se = |c: &[char]| -> Option<usize> {
        if c.first()? != &'s' {
            return None;
        }
        let mut i = 1;
        while i < c.len() && c[i].is_ascii_digit() {
            i += 1;
        }
        if i == 1 {
            return None;
        }
        // Optional separator
        if i < c.len() && matches!(c[i], '.' | '-' | ' ') {
            i += 1;
        }
        if c.get(i)? != &'e' {
            return None;
        }
        i += 1;
        let mut j = i;
        while j < c.len() && c[j].is_ascii_digit() {
            j += 1;
        }
        if j == i {
            return None;
        }
        Some(j)
    };
    // NxNN (e.g., 1x03)
    let starts_with_axb = |c: &[char]| -> Option<usize> {
        let mut i = 0;
        while i < c.len() && c[i].is_ascii_digit() {
            i += 1;
        }
        if i == 0 {
            return None;
        }
        if c.get(i)? != &'x' {
            return None;
        }
        i += 1;
        let mut j = i;
        while j < c.len() && c[j].is_ascii_digit() {
            j += 1;
        }
        if j == i {
            return None;
        }
        Some(j)
    };
    // E03 / E03.
    let starts_with_e = |c: &[char]| -> Option<usize> {
        if c.first()? != &'e' {
            return None;
        }
        let mut i = 1;
        while i < c.len() && c[i].is_ascii_digit() {
            i += 1;
        }
        if i == 1 {
            return None;
        }
        Some(i)
    };

    let end = starts_with_se(&chars)
        .or_else(|| starts_with_axb(&chars))
        .or_else(|| starts_with_e(&chars));
    if let Some(mut end) = end {
        while end < chars.len() && matches!(chars[end], ' ' | '_' | '-' | '.' | ':') {
            end += 1;
        }
        // Need to slice the ORIGINAL string by char count, not the
        // lowercased one (length-wise they're identical for our inputs,
        // but be safe by counting chars).
        return s.chars().skip(end).collect::<String>().trim().to_string();
    }
    s.to_string()
}

// ── Manual TMDb picker ──────────────────────────────────────────────

/// Apply a specific TMDb id to an identity, replacing the existing
/// metadata. Used by the right-click "Replace metadata from TMDb…" flow
/// when auto-enrichment picked the wrong movie. Sets the manual flag
/// on title + year so future auto-runs don't undo the user's choice.
#[tauri::command(async)]
pub fn library_apply_tmdb_id(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    tmdb_id: u32,
) -> Result<(), String> {
    apply_tmdb_id_core(&db, identity_id, tmdb_id)
}

/// Core of apply_tmdb_id — callable from the HTTP host server too.
pub fn apply_tmdb_id_core(
    db: &LibraryDb,
    identity_id: i64,
    tmdb_id: u32,
) -> Result<(), String> {
    let started = std::time::Instant::now();
    crate::log!(
        "library",
        "apply_tmdb_id: identity_id={identity_id} tmdb_id={tmdb_id} — fetching details from TMDb"
    );
    let details = crate::tmdb::details(tmdb_id)?;
    crate::log!(
        "library",
        "apply_tmdb_id: TMDb details OK in {:?}, title=\"{}\" poster={}",
        started.elapsed(),
        details.title,
        details.poster_url.is_some()
    );
    let app_local_data_dir = {
        // Re-derive the app local data dir the same way orchestrator does
        // via the same env var Tauri uses. Falls back to %LOCALAPPDATA%.
        std::env::var("LOCALAPPDATA")
            .map(std::path::PathBuf::from)
            .unwrap_or_else(|_| std::path::PathBuf::from("."))
            .join("com.fvp.desktop")
    };
    let poster_local_path: Option<String> = match details.poster_url.as_deref() {
        Some(url) => {
            let poster_started = std::time::Instant::now();
            crate::log!("library", "apply_tmdb_id: downloading poster {url}");
            match crate::library::poster_cache::fetch_to_cache(
                db,
                &app_local_data_dir,
                url,
            ) {
                Ok(p) => {
                    crate::log!(
                        "library",
                        "apply_tmdb_id: poster cached in {:?} → {}",
                        poster_started.elapsed(),
                        p.display()
                    );
                    Some(p.to_string_lossy().into_owned())
                }
                Err(e) => {
                    crate::log!("library", "apply_tmdb_id: poster cache FAILED: {e}");
                    None
                }
            }
        }
        None => {
            crate::log!("library", "apply_tmdb_id: TMDb returned no poster");
            None
        }
    };

    let now = now_unix();
    let stars_json =
        serde_json::to_string(&details.top_cast).unwrap_or_else(|_| "[]".into());
    let genres_json =
        serde_json::to_string(&details.genres).unwrap_or_else(|_| "[]".into());
    // Use TMDb's runtime when we have nothing locally. The runtime is in
    // minutes; convert to ms. Don't clobber a non-zero duration that
    // came from somewhere more authoritative (the indexer's libmpv
    // probe path will overwrite this with the true file runtime when
    // it lands; for now this is the best signal we have).
    let tmdb_duration_ms: Option<i64> =
        details.runtime_minutes.map(|m| (m as i64) * 60_000);
    let conn = db.lock();
    conn.execute(
        "UPDATE library_identities SET
            tmdb_id = ?1,
            movie_title = ?2,
            movie_year = ?3,
            movie_director = ?4,
            movie_plot = ?5,
            movie_stars_json = ?6,
            genres_json = ?7,
            imdb_id = ?8,
            imdb_rating = ?9,
            poster_url = ?10,
            poster_local_path = ?11,
            duration_ms = CASE
                WHEN duration_ms > 0 THEN duration_ms
                ELSE COALESCE(?14, 0)
            END,
            manual_title = 1,
            manual_year = 1,
            manual_director = 1,
            manual_plot = 1,
            manual_thumbnail = 1,
            -- User explicitly picked this TMDb match. Clear the
            -- wipe-was-deliberate flag so background enrichment is
            -- allowed again going forward.
            metadata_user_removed = 0,
            last_updated_at = ?12
         WHERE id = ?13",
        params![
            details.tmdb_id as i64,
            details.title,
            details.release_year.map(|y| y as i64),
            details.director,
            details.overview,
            stars_json,
            genres_json,
            details.imdb_id,
            details.vote_average,
            details.poster_url,
            poster_local_path,
            now,
            identity_id,
            tmdb_duration_ms,
        ],
    )
    .map_err(|e| format!("apply tmdb id: {e}"))?;

    // Best-effort resolution: most curated libraries embed it in the
    // filename ("1080p", "720p", "4K", "2160p"). Parse the file path(s)
    // for this identity and write resolution when we can. This avoids
    // shipping a real video-probe binary just to populate a column.
    // Only writes when the file's resolution column is currently NULL,
    // so user-curated values (or future probes) win.
    {
        let mut stmt = conn
            .prepare(
                "SELECT id, path FROM library_files
                 WHERE identity_id = ?1 AND (resolution IS NULL OR resolution = '')",
            )
            .map_err(|e| format!("prepare files for res: {e}"))?;
        let rows: Vec<(i64, String)> = stmt
            .query_map(params![identity_id], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?))
            })
            .map_err(|e| format!("query files for res: {e}"))?
            .filter_map(|r| r.ok())
            .collect();
        for (file_id, path) in rows {
            if let Some(res) = parse_resolution_from_filename(&path) {
                let _ = conn.execute(
                    "UPDATE library_files SET resolution = ?1 WHERE id = ?2",
                    params![res, file_id],
                );
            }
        }
    }
    crate::log!(
        "library",
        "apply_tmdb_id: DONE in {:?} (identity_id={identity_id})",
        started.elapsed()
    );
    Ok(())
}

// ── Custom thumbnails + Explorer / website helpers ─────────────────

/// Set a user-uploaded custom thumbnail for an identity. Flips
/// `manual_thumbnail = 1` so subsequent TMDb enrichment leaves it alone
/// (per directive: "Manually-uploaded thumbs are NOT automatically
/// replaced. Allow users to change that in settings; default is that
/// they're not auto-replaced").
#[tauri::command(async)]
pub fn library_set_custom_thumbnail(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    path: Option<String>,
) -> Result<(), String> {
    set_custom_thumbnail_core(&db, identity_id, path)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SniffedImage {
    Jpeg,
    Png,
    Webp,
    Gif,
    Bmp,
    Tiff,
}

/// Identify an image by its magic bytes. Errors for anything that isn't
/// one of the supported image formats.
fn sniff_image_kind(src: &std::path::Path) -> Result<SniffedImage, String> {
    use std::io::Read;
    let mut head = [0u8; 16];
    let mut f = std::fs::File::open(src).map_err(|e| format!("open thumbnail: {e}"))?;
    let mut n = 0;
    while n < head.len() {
        match f.read(&mut head[n..]) {
            Ok(0) => break,
            Ok(k) => n += k,
            Err(e) => return Err(format!("read thumbnail: {e}")),
        }
    }
    let h = &head[..n];
    let kind = if h.starts_with(&[0xFF, 0xD8, 0xFF]) {
        SniffedImage::Jpeg
    } else if h.starts_with(&[0x89, b'P', b'N', b'G', 0x0D, 0x0A, 0x1A, 0x0A]) {
        SniffedImage::Png
    } else if h.len() >= 12 && &h[0..4] == b"RIFF" && &h[8..12] == b"WEBP" {
        SniffedImage::Webp
    } else if h.starts_with(b"GIF87a") || h.starts_with(b"GIF89a") {
        SniffedImage::Gif
    } else if h.starts_with(b"BM") && h.len() >= 14 {
        SniffedImage::Bmp
    } else if h.starts_with(&[b'I', b'I', 0x2A, 0x00]) || h.starts_with(&[b'M', b'M', 0x00, 0x2A]) {
        SniffedImage::Tiff
    } else {
        return Err(
            "That file isn't a supported image (JPEG, PNG, WebP, GIF, BMP or TIFF).".to_string(),
        );
    };
    Ok(kind)
}

pub fn set_custom_thumbnail_core(
    db: &LibraryDb,
    identity_id: i64,
    path: Option<String>,
) -> Result<(), String> {
    let now = now_unix();
    // When the user provides a source path, copy it next to EVERY video
    // file under this identity. Filename pattern is
    // `<media-basename>.fvp-thumb.<ext>` so the thumb stays adjacent to
    // its movie — survives drive-share renames, travels with the media
    // to another machine, and is discoverable by anyone browsing the
    // folder. We store the FIRST file's thumb path on the identity for
    // display; if that file is later deleted, other copies of the
    // thumb under sibling files still exist (we just don't follow up
    // to swap the stored path yet — a future fallback).
    let stored_path: Option<String> = match path.as_deref() {
        None => None,
        Some(src_str) => {
            let src = std::path::Path::new(src_str);
            if !src.exists() {
                return Err(format!("Source file not found: {src_str}"));
            }
            // Security: the output becomes `<media>.fvp-thumb.<ext>`, which
            // the LAN Host serves via /v1/poster. Decide by the file's
            // magic bytes, never by its name, so a non-image (e.g. an SSH
            // key renamed or extensionless) can't be copied out.
            // Browser-renderable types get a verbatim byte copy (fast, no
            // re-encode); bmp / tiff get decoded and re-encoded as JPEG so
            // the webview can display them. jpeg → jpg so the sibling
            // filename is predictable.
            let (ext, needs_convert) = match sniff_image_kind(src)? {
                SniffedImage::Jpeg => ("jpg".to_string(), false),
                SniffedImage::Png => ("png".to_string(), false),
                SniffedImage::Webp => ("webp".to_string(), false),
                SniffedImage::Gif => ("gif".to_string(), false),
                SniffedImage::Bmp | SniffedImage::Tiff => ("jpg".to_string(), true),
            };
            // Pull every file path under this identity. Order by id so
            // the "first" we pick to store is stable.
            let conn = db.lock();
            let mut stmt = conn
                .prepare(
                    "SELECT path FROM library_files
                     WHERE identity_id = ?1 AND is_missing = 0
                     ORDER BY id ASC",
                )
                .map_err(|e| format!("prepare list files: {e}"))?;
            let media_paths: Vec<String> = stmt
                .query_map(params![identity_id], |r| r.get::<_, String>(0))
                .map_err(|e| format!("query files: {e}"))?
                .filter_map(|r| r.ok())
                .collect();
            drop(stmt);
            drop(conn);
            if media_paths.is_empty() {
                return Err(
                    "No accessible video files for this identity — can't save thumbnail next to media.".into(),
                );
            }
            let mut first_thumb: Option<String> = None;
            let mut copied = 0u32;
            let mut failed = 0u32;
            for media_str in &media_paths {
                let media = std::path::Path::new(media_str);
                let Some(stem) = media.file_stem().and_then(|s| s.to_str()) else {
                    continue;
                };
                let Some(parent) = media.parent() else { continue };
                let thumb_name = format!("{stem}.fvp-thumb.{ext}");
                let dst = parent.join(&thumb_name);
                // Retry up to 3 times with a small backoff. Windows
                // Explorer / Search / Indexer commonly grab a brief
                // exclusive lock on newly-written image files (for
                // thumbnail extraction). A single attempt during that
                // window fails with os error 32 ("being used by
                // another process") even though the file becomes
                // copyable a few hundred ms later.
                let mut last_err: Option<std::io::Error> = None;
                let mut succeeded = false;
                for attempt in 0..3 {
                    let attempt_result: std::io::Result<()> = if needs_convert {
                        // Decode whatever the user picked + re-encode as
                        // JPEG so the browser can display it. The image
                        // crate handles jfif, bmp, tiff, etc. with the
                        // features enabled in Cargo.toml.
                        match image::ImageReader::open(src)
                            .and_then(|r| r.with_guessed_format())
                        {
                            Ok(reader) => match reader.decode() {
                                Ok(img) => img
                                    .save_with_format(
                                        &dst,
                                        image::ImageFormat::Jpeg,
                                    )
                                    .map_err(|e| {
                                        std::io::Error::new(
                                            std::io::ErrorKind::Other,
                                            format!("convert: {e}"),
                                        )
                                    }),
                                Err(e) => Err(std::io::Error::new(
                                    std::io::ErrorKind::InvalidData,
                                    format!("decode: {e}"),
                                )),
                            },
                            Err(e) => Err(e),
                        }
                    } else {
                        std::fs::copy(src, &dst).map(|_| ())
                    };
                    match attempt_result {
                        Ok(()) => {
                            succeeded = true;
                            break;
                        }
                        Err(e) => {
                            last_err = Some(e);
                            if attempt < 2 {
                                std::thread::sleep(
                                    std::time::Duration::from_millis(
                                        150 * (attempt + 1) as u64,
                                    ),
                                );
                            }
                        }
                    }
                }
                match (succeeded, last_err) {
                    (true, _) => {
                        copied += 1;
                        if first_thumb.is_none() {
                            first_thumb =
                                Some(dst.to_string_lossy().into_owned());
                        }
                    }
                    (false, Some(e)) => {
                        failed += 1;
                        crate::log!(
                            "library",
                            "set_custom_thumbnail: failed to write {} after 3 retries: {e}",
                            dst.display()
                        );
                    }
                    (false, None) => {
                        // Can't happen — the loop always sets last_err on error.
                        failed += 1;
                    }
                }
            }
            crate::log!(
                "library",
                "set_custom_thumbnail: identity_id={identity_id} wrote {copied}/{} sibling thumb(s) ({failed} failed)",
                media_paths.len()
            );
            if first_thumb.is_none() {
                return Err(
                    "Couldn't write the thumbnail next to any of this identity's files. Check share permissions.".into(),
                );
            }
            first_thumb
        }
    };
    let conn = db.lock();
    let manual: i64 = if stored_path.is_some() { 1 } else { 0 };
    conn.execute(
        "UPDATE library_identities
         SET custom_thumbnail_path = ?1, manual_thumbnail = ?2, last_updated_at = ?3
         WHERE id = ?4",
        params![stored_path, manual, now, identity_id],
    )
    .map_err(|e| format!("set custom thumbnail: {e}"))?;
    if path.is_none() {
        crate::log!(
            "library",
            "set_custom_thumbnail: identity_id={identity_id} cleared"
        );
    }
    Ok(())
}

/// Open a file's containing folder in the OS file explorer. Convenience
/// for "Show in Explorer" / "Reveal in Finder" right-click menus.
///
/// Windows note: `explorer.exe /select,<path>` is a single weird-looking
/// argument that std::process::Command's normal quoting mangles (it
/// double-quotes the whole thing, which Explorer parses as a literal
/// filename to open, not a /select switch). We use `raw_arg` on Windows
/// so the argument hits Explorer exactly as composed. UNC paths
/// (`\\server\share\path`) need extra-careful quoting — Explorer wants
/// the path quoted but the /select, prefix NOT quoted.
#[tauri::command(async)]
pub fn library_reveal_in_explorer(
    db: State<'_, LibraryDb>,
    app: tauri::AppHandle,
    path: String,
) -> Result<(), String> {
    crate::log!("library", "reveal_in_explorer: {path}");
    let p = std::path::Path::new(&path);
    let Some(parent) = p.parent() else {
        return Err("path has no parent folder".into());
    };
    if !p.exists() {
        // Lazy is_missing: mark the row(s) for this path missing right
        // now. Saves the user from waiting for the next periodic scan
        // to discover what they already know. The UI listens for
        // 'library:items-changed' and refreshes thumbnails so the red
        // ✕ shows up immediately.
        let flagged = crate::library::index::mark_path_missing(&db, &path);
        if flagged > 0 {
            crate::log!(
                "library",
                "reveal_in_explorer: file missing - flagged {flagged} row(s) is_missing=1 on demand"
            );
            let _ = app.emit("library:list-changed", ());
        } else {
            crate::log!("library", "reveal_in_explorer: file missing");
        }
        return Err(format!("File not found: {path}"));
    }
    #[cfg(target_os = "windows")]
    {
        use std::os::windows::process::CommandExt;
        // raw_arg passes the string to Explorer verbatim. The space
        // between explorer and the arg is added automatically by spawn.
        // Path goes in double-quotes so spaces / parens / UNC backslashes
        // pass through cleanly; /select, prefix is NOT quoted.
        let raw = format!("/select,\"{}\"", path);
        let spawn_select = std::process::Command::new("explorer.exe")
            .raw_arg(&raw)
            .spawn();
        match spawn_select {
            Ok(_) => return Ok(()),
            Err(e) => {
                crate::log!(
                    "library",
                    "reveal_in_explorer /select failed: {e} (falling back to parent folder)"
                );
            }
        }
        // Fallback: just open the parent folder (no highlight). Better
        // than nothing if the /select form was rejected.
        if std::process::Command::new("explorer.exe")
            .raw_arg(format!("\"{}\"", parent.display()))
            .spawn()
            .is_err()
        {
            return Err("Failed to launch Explorer.".into());
        }
    }
    #[cfg(target_os = "macos")]
    {
        let _ = std::process::Command::new("open").arg("-R").arg(p).spawn();
    }
    #[cfg(all(not(target_os = "windows"), not(target_os = "macos")))]
    {
        let _ = std::process::Command::new("xdg-open").arg(parent).spawn();
    }
    Ok(())
}

// ── PIN + library settings ───────────────────────────────────────────

const PIN_KEY: &str = "family_view_pin_hash";
const FAMILY_VIEW_ENABLED_KEY: &str = "family_view_enabled";
const FAMILY_VIEW_ALLOWED_KEY: &str = "family_view_allowed";
const CLOCK_FORMAT_KEY: &str = "clock_format"; // "12h" or "24h"
const DELETE_DEFAULT_KEY: &str = "delete_default"; // "remove" or "recycle"

// ── Networked-Library settings (Phase 1: persistence only) ───────────
//
// `library_mode` picks one of three roles for THIS install:
//   - "standalone"  — DB local, no networking. Default for fresh installs.
//   - "host"        — DB local AND serves a LAN HTTP API to clients.
//                     The home folder on the network share holds the
//                     shared poster cache + auth token + discovery file
//                     so Clients can find this Host.
//   - "client"      — Talks to a remote Host over the LAN; this install's
//                     local DB is only a cache (Phase 3 offline mode).
// Phase 1 ships the persistence + UI only. The actual HTTP server and
// Client networking land in Phase 2. Keeping these settings in place
// now means Phase 2 only needs to read them, not migrate them.
const LIBRARY_MODE_KEY: &str = "library_mode"; // "standalone" | "host" | "client"
const HOME_FOLDER_PATH_KEY: &str = "home_folder_path"; // absolute path to shared folder
const HOST_ADDRESS_KEY: &str = "host_address"; // e.g. "http://192.168.1.7:42171" (Client mode)
const HOST_AUTH_TOKEN_KEY: &str = "host_auth_token"; // 32-byte hex; shared via home folder file
// Optional read-only device key (Host side). DB only — never written to the home folder.
const HOST_READONLY_TOKEN_KEY: &str = host_server::HOST_READONLY_TOKEN_KEY;
// Client side: a key typed in by hand (e.g. the Host's read-only key).
// When set it overrides the `auth-token` file read from the home folder.
const CLIENT_DEVICE_KEY_KEY: &str = "client_device_key";
const FIRST_RUN_WIZARD_KEY: &str = "first_run_wizard_completed"; // "1" once shown

/// Salted argon2id PHC string. The PIN hash travels in the shared sync DB,
/// so an unsalted SHA-256 of a short PIN was reversible in seconds by anyone
/// who could read the share (audit 2026-12-23 H3).
fn hash_pin(pin: &str) -> String {
    use argon2::password_hash::{rand_core::OsRng, PasswordHasher, SaltString};
    let salt = SaltString::generate(&mut OsRng);
    argon2::Argon2::default()
        .hash_password(pin.as_bytes(), &salt)
        .map(|h| h.to_string())
        .unwrap_or_else(|_| legacy_hash_pin(pin))
}

/// The pre-2026-12-23 format (plain SHA-256 hex). Still accepted so existing
/// PINs keep working; upgraded to argon2 on the next correct entry.
fn legacy_hash_pin(pin: &str) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(pin.as_bytes());
    format!("{:x}", h.finalize())
}

/// `(matches, needs_upgrade)` for a stored PIN hash in either format.
fn verify_pin_hash(stored: &str, pin: &str) -> (bool, bool) {
    if stored.starts_with("$argon2") {
        use argon2::password_hash::{PasswordHash, PasswordVerifier};
        let ok = PasswordHash::new(stored)
            .map(|h| argon2::Argon2::default().verify_password(pin.as_bytes(), &h).is_ok())
            .unwrap_or(false);
        (ok, false)
    } else {
        let ok = stored == legacy_hash_pin(pin);
        (ok, ok)
    }
}

// ── Family-View PIN speed bump ───────────────────────────────────────
//
// Per directive the PIN is "a speed bump for kids, not a lockdown", so
// this is deliberately simple: an in-memory counter (resets when the app
// restarts). After PIN_BURST wrong tries in a row every PIN check is
// refused for 60 s; each further burst doubles the wait, capped at 5 min.
// A correct PIN resets everything. Every PIN-checking path goes through
// `check_pin_with_lockout`, so the counter is shared.

const PIN_BURST: u32 = 5;
const PIN_LOCK_BASE_SECS: u64 = 60;
const PIN_LOCK_MAX_SECS: u64 = 300;

#[derive(Debug, Default)]
pub(crate) struct PinLockout {
    /// Wrong tries since the last lock (or the last success).
    failures: u32,
    /// How many locks have been applied since the last success.
    bursts: u32,
    locked_until: Option<std::time::Instant>,
}

impl PinLockout {
    pub(crate) const fn new() -> Self {
        Self { failures: 0, bursts: 0, locked_until: None }
    }

    /// Seconds left on the current lock, or None when not locked.
    fn remaining_secs(&self, now: std::time::Instant) -> Option<u64> {
        match self.locked_until {
            Some(t) if t > now => Some((t - now).as_secs().max(1)),
            _ => None,
        }
    }

    fn record_failure(&mut self, now: std::time::Instant) {
        self.failures += 1;
        if self.failures >= PIN_BURST {
            let secs = PIN_LOCK_BASE_SECS
                .saturating_mul(1u64 << self.bursts.min(10))
                .min(PIN_LOCK_MAX_SECS);
            self.locked_until = Some(now + std::time::Duration::from_secs(secs));
            self.bursts = self.bursts.saturating_add(1);
            self.failures = 0;
        }
    }

    fn record_success(&mut self) {
        *self = Self::new();
    }
}

static PIN_LOCKOUT: std::sync::Mutex<PinLockout> = std::sync::Mutex::new(PinLockout::new());

fn lockout_message(remaining_secs: u64) -> String {
    if remaining_secs <= 60 {
        "Too many tries. Wait a minute.".into()
    } else {
        format!(
            "Too many tries. Wait {} minutes.",
            remaining_secs.div_ceil(60)
        )
    }
}

/// Check `pin` against the stored hash, through the speed-bump lockout.
/// `Ok(true)` = correct (or no PIN set), `Ok(false)` = wrong,
/// `Err(..)` = locked out (message is shown to the user as-is).
fn check_pin_with_lockout(
    conn: &rusqlite::Connection,
    lockout: &std::sync::Mutex<PinLockout>,
    pin: &str,
    now: std::time::Instant,
) -> Result<bool, String> {
    let Some(stored) = crate::library::db::get_setting(conn, PIN_KEY)? else {
        return Ok(true);
    };
    let mut lk = lockout.lock().unwrap_or_else(|p| p.into_inner());
    if let Some(rem) = lk.remaining_secs(now) {
        return Err(lockout_message(rem));
    }
    let (ok, upgrade) = verify_pin_hash(&stored, pin);
    if ok {
        lk.record_success();
        if upgrade {
            let _ = crate::library::db::set_setting(conn, PIN_KEY, &hash_pin(pin));
        }
        Ok(true)
    } else {
        lk.record_failure(now);
        crate::log!("library", "family-view PIN: wrong PIN entered");
        Ok(false)
    }
}

/// Like `check_pin_with_lockout`, but a wrong PIN is an error too.
/// Used by the commands that change Family-View state.
fn require_pin(
    conn: &rusqlite::Connection,
    lockout: &std::sync::Mutex<PinLockout>,
    pin: Option<&str>,
    now: std::time::Instant,
) -> Result<(), String> {
    if crate::library::db::get_setting(conn, PIN_KEY)?.is_none() {
        return Ok(());
    }
    if check_pin_with_lockout(conn, lockout, pin.unwrap_or_default(), now)? {
        Ok(())
    } else {
        Err("Wrong PIN.".into())
    }
}

/// True when a Family-View PIN is set. Used by Settings to gate UI state.
#[tauri::command(async)]
pub fn library_has_pin(db: State<'_, LibraryDb>) -> Result<bool, String> {
    let conn = db.lock();
    Ok(crate::library::db::get_setting(&conn, PIN_KEY)?.is_some())
}

/// Verify a PIN without changing anything. Frontend uses this to gate
/// disabling Family View or changing the PIN itself. Returns an error
/// (not `false`) while the speed-bump lockout is active.
#[tauri::command(async)]
pub fn library_verify_pin(
    db: State<'_, LibraryDb>,
    pin: String,
) -> Result<bool, String> {
    let conn = db.lock();
    check_pin_with_lockout(&conn, &PIN_LOCKOUT, &pin, std::time::Instant::now())
}

/// Set or change the PIN. When changing (PIN already set), `current_pin`
/// MUST match. When clearing, pass `new_pin = None`. Frontend should
/// validate length (4 digits) before calling.
#[tauri::command(async)]
pub fn library_set_pin(
    db: State<'_, LibraryDb>,
    new_pin: Option<String>,
    current_pin: Option<String>,
) -> Result<(), String> {
    let conn = db.lock();
    set_pin_core(
        &conn,
        &PIN_LOCKOUT,
        new_pin,
        current_pin,
        std::time::Instant::now(),
    )
}

fn set_pin_core(
    conn: &rusqlite::Connection,
    lockout: &std::sync::Mutex<PinLockout>,
    new_pin: Option<String>,
    current_pin: Option<String>,
    now: std::time::Instant,
) -> Result<(), String> {
    if crate::library::db::get_setting(conn, PIN_KEY)?.is_some()
        && !check_pin_with_lockout(conn, lockout, current_pin.as_deref().unwrap_or_default(), now)?
    {
        return Err("Current PIN is incorrect.".into());
    }
    match new_pin {
        Some(p) => {
            if p.len() != 4 || !p.chars().all(|c| c.is_ascii_digit()) {
                return Err("PIN must be exactly 4 digits.".into());
            }
            crate::library::db::set_setting(conn, PIN_KEY, &hash_pin(&p))?;
        }
        None => {
            // Clearing the PIN also disables Family View permission, so
            // a future un-PINed user can't have it stuck on.
            conn.execute(
                "DELETE FROM library_settings WHERE key IN (?1, ?2, ?3)",
                params![PIN_KEY, FAMILY_VIEW_ALLOWED_KEY, FAMILY_VIEW_ENABLED_KEY],
            )
            .map_err(|e| format!("clear pin: {e}"))?;
        }
    }
    Ok(())
}

/// Enable Family View capability (the feature itself, not the runtime
/// toggle). Per directive: only available when a PIN is set. Turning
/// the capability OFF while Family View is ON would switch Family View
/// off too, so that path needs the PIN (`pin`) and clears the toggle.
#[tauri::command(async)]
pub fn library_set_family_view_allowed(
    db: State<'_, LibraryDb>,
    allowed: bool,
    pin: Option<String>,
) -> Result<(), String> {
    crate::log!("library", "set_family_view_allowed → {allowed}");
    let conn = db.lock();
    set_family_view_allowed_core(
        &conn,
        &PIN_LOCKOUT,
        allowed,
        pin.as_deref(),
        std::time::Instant::now(),
    )
}

fn set_family_view_allowed_core(
    conn: &rusqlite::Connection,
    lockout: &std::sync::Mutex<PinLockout>,
    allowed: bool,
    pin: Option<&str>,
    now: std::time::Instant,
) -> Result<(), String> {
    if allowed && crate::library::db::get_setting(conn, PIN_KEY)?.is_none() {
        return Err("Set a PIN first.".into());
    }
    if !allowed {
        let enabled = crate::library::db::get_setting(conn, FAMILY_VIEW_ENABLED_KEY)?
            .as_deref()
            == Some("1");
        if enabled {
            require_pin(conn, lockout, pin, now)?;
            crate::library::db::set_setting(conn, FAMILY_VIEW_ENABLED_KEY, "0")?;
        }
    }
    crate::library::db::set_setting(
        conn,
        FAMILY_VIEW_ALLOWED_KEY,
        if allowed { "1" } else { "0" },
    )?;
    Ok(())
}

/// Turn the Family View runtime toggle on/off. Turning it ON needs no
/// PIN; turning it OFF requires the PIN (`pin`), checked here through
/// the same speed-bump lockout as `library_verify_pin`.
#[tauri::command(async)]
pub fn library_set_family_view_enabled(
    db: State<'_, LibraryDb>,
    enabled: bool,
    pin: Option<String>,
) -> Result<(), String> {
    crate::log!("library", "set_family_view_enabled → {enabled}");
    let conn = db.lock();
    set_family_view_enabled_core(
        &conn,
        &PIN_LOCKOUT,
        enabled,
        pin.as_deref(),
        std::time::Instant::now(),
    )
}

fn set_family_view_enabled_core(
    conn: &rusqlite::Connection,
    lockout: &std::sync::Mutex<PinLockout>,
    enabled: bool,
    pin: Option<&str>,
    now: std::time::Instant,
) -> Result<(), String> {
    if enabled
        && crate::library::db::get_setting(conn, FAMILY_VIEW_ALLOWED_KEY)?
            .as_deref()
            != Some("1")
    {
        return Err("Family View isn't allowed yet — enable it in Settings.".into());
    }
    if !enabled {
        require_pin(conn, lockout, pin, now)?;
    }
    crate::library::db::set_setting(
        conn,
        FAMILY_VIEW_ENABLED_KEY,
        if enabled { "1" } else { "0" },
    )?;
    Ok(())
}

#[cfg(test)]
mod family_view_pin_tests {
    use super::*;
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    fn conn_with_pin(pin: Option<&str>) -> rusqlite::Connection {
        let conn = rusqlite::Connection::open_in_memory().unwrap();
        conn.execute_batch(
            "CREATE TABLE library_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);",
        )
        .unwrap();
        if let Some(p) = pin {
            crate::library::db::set_setting(&conn, PIN_KEY, &hash_pin(p)).unwrap();
        }
        conn
    }

    fn enabled(conn: &rusqlite::Connection) -> bool {
        crate::library::db::get_setting(conn, FAMILY_VIEW_ENABLED_KEY)
            .unwrap()
            .as_deref()
            == Some("1")
    }

    #[test]
    fn pin_hash_is_salted_and_legacy_upgrades() {
        // Regression (audit 2026-12-23 H3): same PIN → different hashes.
        assert_ne!(hash_pin("1234"), hash_pin("1234"));
        assert!(hash_pin("1234").starts_with("$argon2"));
        // An old plain-SHA-256 PIN still works and is upgraded on success.
        let conn = conn_with_pin(None);
        crate::library::db::set_setting(&conn, PIN_KEY, &legacy_hash_pin("1234")).unwrap();
        let lk = Mutex::new(PinLockout::default());
        assert_eq!(check_pin_with_lockout(&conn, &lk, "9999", Instant::now()), Ok(false));
        assert!(!crate::library::db::get_setting(&conn, PIN_KEY).unwrap().unwrap().starts_with("$argon2"));
        assert_eq!(check_pin_with_lockout(&conn, &lk, "1234", Instant::now()), Ok(true));
        let stored = crate::library::db::get_setting(&conn, PIN_KEY).unwrap().unwrap();
        assert!(stored.starts_with("$argon2"));
        assert_eq!(check_pin_with_lockout(&conn, &lk, "1234", Instant::now()), Ok(true));
        assert_eq!(check_pin_with_lockout(&conn, &lk, "4321", Instant::now()), Ok(false));
    }

    #[test]
    fn locks_after_five_wrong_then_doubles_and_resets() {
        let conn = conn_with_pin(Some("1234"));
        let lk = Mutex::new(PinLockout::new());
        let t0 = Instant::now();
        for _ in 0..5 {
            assert_eq!(check_pin_with_lockout(&conn, &lk, "0000", t0), Ok(false));
        }
        // Locked — even the right PIN is refused.
        let err = check_pin_with_lockout(&conn, &lk, "1234", t0).unwrap_err();
        assert_eq!(err, "Too many tries. Wait a minute.");
        // After 60 s it works again; another burst locks for 120 s.
        let t1 = t0 + Duration::from_secs(61);
        for _ in 0..5 {
            assert_eq!(check_pin_with_lockout(&conn, &lk, "9999", t1), Ok(false));
        }
        assert!(check_pin_with_lockout(&conn, &lk, "1234", t1 + Duration::from_secs(90)).is_err());
        // Third burst: 240 s; fourth: capped at 300 s.
        let t2 = t1 + Duration::from_secs(121);
        for _ in 0..5 {
            let _ = check_pin_with_lockout(&conn, &lk, "9999", t2);
        }
        assert!(check_pin_with_lockout(&conn, &lk, "1234", t2 + Duration::from_secs(239)).is_err());
        let t3 = t2 + Duration::from_secs(241);
        for _ in 0..5 {
            let _ = check_pin_with_lockout(&conn, &lk, "9999", t3);
        }
        let err = check_pin_with_lockout(&conn, &lk, "1234", t3).unwrap_err();
        assert_eq!(err, "Too many tries. Wait 5 minutes.");
        assert!(check_pin_with_lockout(&conn, &lk, "1234", t3 + Duration::from_secs(299)).is_err());
        // Success after the lock resets the counter fully.
        let t4 = t3 + Duration::from_secs(301);
        assert_eq!(check_pin_with_lockout(&conn, &lk, "1234", t4), Ok(true));
        for _ in 0..4 {
            assert_eq!(check_pin_with_lockout(&conn, &lk, "0000", t4), Ok(false));
        }
        assert_eq!(check_pin_with_lockout(&conn, &lk, "1234", t4), Ok(true));
    }

    #[test]
    fn analytics_family_view_sql_runs() {
        // Validates the Family View filters in analytics_core against
        // the real schema (syntax + bound-parameter counts).
        let dir = tempfile::tempdir().unwrap();
        let db = LibraryDb::open(&dir.path().join("lib.db")).unwrap();
        for fv in [false, true] {
            let snap = analytics_core(&db, 30, None, None, None, fv).unwrap();
            assert_eq!(snap.total_opens, 0);
            analytics_core(&db, 30, Some("x".into()), None, None, fv).unwrap();
            // Errors here are swallowed by analytics_core; check directly.
            compute_series_progress(&db.lock(), 0, i64::MAX, fv).unwrap();
        }
    }

    #[test]
    fn no_pin_always_verifies() {
        let conn = conn_with_pin(None);
        let lk = Mutex::new(PinLockout::new());
        assert_eq!(check_pin_with_lockout(&conn, &lk, "", Instant::now()), Ok(true));
    }

    #[test]
    fn turning_family_view_off_requires_pin() {
        let conn = conn_with_pin(Some("1234"));
        let lk = Mutex::new(PinLockout::new());
        let now = Instant::now();
        set_family_view_allowed_core(&conn, &lk, true, None, now).unwrap();
        set_family_view_enabled_core(&conn, &lk, true, None, now).unwrap();
        assert!(enabled(&conn));
        assert!(set_family_view_enabled_core(&conn, &lk, false, None, now).is_err());
        assert!(set_family_view_enabled_core(&conn, &lk, false, Some("0000"), now).is_err());
        assert!(enabled(&conn));
        // Turning the capability off would also switch it off — PIN needed.
        assert!(set_family_view_allowed_core(&conn, &lk, false, None, now).is_err());
        assert!(enabled(&conn));
        set_family_view_enabled_core(&conn, &lk, false, Some("1234"), now).unwrap();
        assert!(!enabled(&conn));
    }

    #[test]
    fn disabling_capability_with_pin_turns_family_view_off() {
        let conn = conn_with_pin(Some("1234"));
        let lk = Mutex::new(PinLockout::new());
        let now = Instant::now();
        set_family_view_allowed_core(&conn, &lk, true, None, now).unwrap();
        set_family_view_enabled_core(&conn, &lk, true, None, now).unwrap();
        set_family_view_allowed_core(&conn, &lk, false, Some("1234"), now).unwrap();
        assert!(!enabled(&conn));
    }

    #[test]
    fn change_and_clear_pin_require_current_pin_through_lockout() {
        let conn = conn_with_pin(Some("1234"));
        let lk = Mutex::new(PinLockout::new());
        let now = Instant::now();
        assert!(set_pin_core(&conn, &lk, Some("5555".into()), None, now).is_err());
        assert!(set_pin_core(&conn, &lk, None, Some("0000".into()), now).is_err());
        for _ in 0..3 {
            let _ = set_pin_core(&conn, &lk, None, Some("0000".into()), now);
        }
        // 5 wrong tries across set_pin → locked for verify too.
        assert_eq!(
            check_pin_with_lockout(&conn, &lk, "1234", now).unwrap_err(),
            "Too many tries. Wait a minute."
        );
        let later = now + Duration::from_secs(61);
        set_pin_core(&conn, &lk, Some("5555".into()), Some("1234".into()), later).unwrap();
        assert_eq!(check_pin_with_lockout(&conn, &lk, "5555", later), Ok(true));
        set_pin_core(&conn, &lk, None, Some("5555".into()), later).unwrap();
        assert!(crate::library::db::get_setting(&conn, PIN_KEY).unwrap().is_none());
    }
}

#[derive(serde::Serialize)]
pub struct LibrarySettingsSnapshot {
    pub has_pin: bool,
    pub family_view_allowed: bool,
    pub family_view_enabled: bool,
    pub clock_format: String,
    pub delete_default: String,
    pub poster_cache_cap_bytes: u64,
    pub poster_cache_size_bytes: u64,
    // Networked-Library (Phase 1 — persistence only; networking lands in Phase 2).
    pub library_mode: String,            // "standalone" | "host" | "client"
    pub home_folder_path: Option<String>,
    pub home_folder_exists: bool,         // true if the path resolves and is a dir
    pub host_address: Option<String>,
    pub host_auth_token: Option<String>,  // visible in Settings so the user can rotate / share
    /// Host: the optional read-only device key (None = option off).
    /// Local Settings only — the Host's remote `get_settings` never sends it.
    pub host_readonly_token: Option<String>,
    /// Client: manually entered device key overriding the home-folder `auth-token`.
    pub client_device_key: Option<String>,
}

#[tauri::command(async)]
pub fn library_get_settings(
    db: State<'_, LibraryDb>,
    app: AppHandle,
) -> Result<LibrarySettingsSnapshot, String> {
    let conn = db.lock();
    // Pull every setting we need in one IN-list query instead of N
    // separate SELECTs.
    let mut settings: HashMap<String, String> = HashMap::new();
    {
        let mut stmt = conn
            .prepare(
                "SELECT key, value FROM library_settings
                 WHERE key IN (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            )
            .map_err(|e| format!("prepare settings bulk: {e}"))?;
        let rows = stmt
            .query_map(
                params![
                    PIN_KEY,
                    FAMILY_VIEW_ALLOWED_KEY,
                    FAMILY_VIEW_ENABLED_KEY,
                    CLOCK_FORMAT_KEY,
                    DELETE_DEFAULT_KEY,
                    LIBRARY_MODE_KEY,
                    HOME_FOLDER_PATH_KEY,
                    HOST_ADDRESS_KEY,
                    HOST_AUTH_TOKEN_KEY,
                    HOST_READONLY_TOKEN_KEY,
                    CLIENT_DEVICE_KEY_KEY,
                ],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
            )
            .map_err(|e| format!("query settings bulk: {e}"))?;
        for r in rows.flatten() {
            settings.insert(r.0, r.1);
        }
    }
    let has_pin = settings.contains_key(PIN_KEY);
    let family_view_allowed =
        settings.get(FAMILY_VIEW_ALLOWED_KEY).map(|s| s.as_str()) == Some("1");
    let family_view_enabled =
        settings.get(FAMILY_VIEW_ENABLED_KEY).map(|s| s.as_str()) == Some("1");
    let clock_format = settings
        .get(CLOCK_FORMAT_KEY)
        .cloned()
        .unwrap_or_else(|| "12h".to_string());
    let delete_default = settings
        .get(DELETE_DEFAULT_KEY)
        .cloned()
        .unwrap_or_else(|| "remove".to_string());
    let library_mode = settings
        .get(LIBRARY_MODE_KEY)
        .cloned()
        .unwrap_or_else(|| "standalone".to_string());
    let home_folder_path = settings.get(HOME_FOLDER_PATH_KEY).cloned();
    let host_address = settings.get(HOST_ADDRESS_KEY).cloned();
    let host_auth_token = settings.get(HOST_AUTH_TOKEN_KEY).cloned();
    let host_readonly_token = settings.get(HOST_READONLY_TOKEN_KEY).cloned();
    let client_device_key = settings.get(CLIENT_DEVICE_KEY_KEY).cloned();
    let cap = crate::library::poster_cache::get_cap_bytes(&conn);
    // Release the DB before touching the share: `is_dir` on an offline
    // NAS waits out the SMB timeout (~20 s), and holding the lock that
    // long froze every library command and the close-time sync push.
    drop(conn);
    let home_folder_exists = home_folder_path
        .as_deref()
        .map(|p| crate::net_share::reachable(p) && std::path::Path::new(p).is_dir())
        .unwrap_or(false);
    let cache_dir = match app.path().app_local_data_dir() {
        Ok(d) => d.join("poster-cache"),
        Err(_) => std::path::PathBuf::new(),
    };
    // current_size_bytes is now cached internally — first call seeds it
    // by walking the dir once, subsequent calls return the running tally.
    let cache_size = crate::library::poster_cache::current_size_bytes(&cache_dir);
    Ok(LibrarySettingsSnapshot {
        has_pin,
        family_view_allowed,
        family_view_enabled,
        clock_format,
        delete_default,
        poster_cache_cap_bytes: cap,
        poster_cache_size_bytes: cache_size,
        library_mode,
        home_folder_path,
        home_folder_exists,
        host_address,
        host_auth_token,
        host_readonly_token,
        client_device_key,
    })
}

// ── Networked-Library commands (Phase 1) ─────────────────────────────

/// Set this install's role. When entering Host mode, also starts the
/// LAN HTTP server (Phase 2). When leaving Host mode, gracefully
/// shuts it down. Client-mode networking is wired in Phase 2b.
#[tauri::command(async)]
pub fn library_set_mode(
    db: State<'_, LibraryDb>,
    supervisor: State<'_, HostSupervisor>,
    app: AppHandle,
    mode: String,
) -> Result<(), String> {
    if mode != "standalone" && mode != "host" && mode != "client" && mode != "sync" {
        return Err(format!(
            "Mode must be 'standalone', 'host', 'client', or 'sync' (got '{mode}')"
        ));
    }
    crate::log!("library", "set_mode → {mode}");
    let (current_mode, token, home) = {
        let conn = db.lock();
        crate::library::db::set_setting(&conn, LIBRARY_MODE_KEY, &mode)?;
        // If switching INTO Host and we don't have a token yet, mint one
        // now so Settings can display it immediately. Token is 32 random
        // bytes hex-encoded. Rotation is a separate command.
        let token = match crate::library::db::get_setting(&conn, HOST_AUTH_TOKEN_KEY)? {
            Some(t) => t,
            None => {
                let t = mint_auth_token();
                crate::library::db::set_setting(&conn, HOST_AUTH_TOKEN_KEY, &t)?;
                crate::log!(
                    "library",
                    "set_mode: minted Host auth token (len={})",
                    t.len()
                );
                t
            }
        };
        let home = crate::library::db::get_setting(&conn, HOME_FOLDER_PATH_KEY)?;
        (mode.clone(), token, home)
    };
    // Server lifecycle: only running when mode == "host". When the
    // CURRENT mode change includes a tear_down, give the previous
    // axum task a moment to release the port before bring_up tries
    // to bind again. Cheap and avoids a silent EADDRINUSE.
    match current_mode.as_str() {
        "host" => {
            if supervisor.is_running() {
                tear_down(&supervisor);
                std::thread::sleep(std::time::Duration::from_millis(250));
            }
            bring_up(&db, &supervisor, &token, home.as_deref(), &app);
        }
        _ => tear_down(&supervisor),
    }
    Ok(())
}

/// Set the home folder. When the path is Some, bootstrap the on-disk
/// structure (poster-cache/, README.txt, auth-token file, host-discovery
/// placeholder). When changing FROM an existing path TO a new one, the
/// `poster-cache/` directory is copied over so the user doesn't lose
/// cached posters.
///
/// IMPORTANT: the library DB itself is NEVER on the home folder (SQLite
/// over SMB corrupts). Switching the home folder does not lose your
/// library, tags, collections, series, watch history, profiles, or
/// custom thumbnails — those all live elsewhere:
///   - DB: $LOCALAPPDATA on the Host
///   - profiles (.free): next to each video file
///   - custom thumbs (.fvp-thumb.jpg): next to each video file
///   - poster cache: in the home folder (migrated on change)
#[tauri::command(async)]
pub fn library_set_home_folder(
    db: State<'_, LibraryDb>,
    supervisor: State<'_, HostSupervisor>,
    path: Option<String>,
) -> Result<(), String> {
    // Read the PREVIOUS home folder before we change anything, so we
    // can migrate contents when the user picks a new one.
    let previous_home: Option<String> = {
        let conn = db.lock();
        crate::library::db::get_setting(&conn, HOME_FOLDER_PATH_KEY)?
    };
    match path.as_deref() {
        None => {
            crate::log!("library", "set_home_folder → cleared");
            let conn = db.lock();
            conn.execute(
                "DELETE FROM library_settings WHERE key = ?1",
                params![HOME_FOLDER_PATH_KEY],
            )
            .map_err(|e| format!("clear home folder: {e}"))?;
            return Ok(());
        }
        Some(p) => {
            let pb = std::path::PathBuf::from(p);
            if !pb.exists() {
                return Err(format!("Path does not exist: {p}"));
            }
            if !pb.is_dir() {
                return Err(format!("Path is not a directory: {p}"));
            }
            // Migrate the poster cache from the OLD home folder if there
            // was one and it's different from the new one. Best-effort —
            // log + continue on copy failures. We don't BLOCK on this
            // because (a) posters can be re-fetched from TMDb anyway,
            // and (b) the old folder may already be unreachable (the
            // whole reason the user is moving the home).
            if let Some(prev) = previous_home.as_deref() {
                let prev_pb = std::path::PathBuf::from(prev);
                // Prefer canonical comparison, but UNC paths often
                // can't canonicalize (the SMB share may be momentarily
                // unreachable, or canonicalize returns the extended-
                // length form on Windows). Fall back to a normalized
                // string compare so a momentary share blip doesn't
                // make us SKIP migration thinking it's the same path.
                let same = match (prev_pb.canonicalize(), pb.canonicalize()) {
                    (Ok(a), Ok(b)) => a == b,
                    _ => {
                        let norm = |p: &std::path::Path| {
                            p.to_string_lossy()
                                .replace('\\', "/")
                                .trim_end_matches('/')
                                .to_lowercase()
                        };
                        norm(&prev_pb) == norm(&pb)
                    }
                };
                if !same && prev_pb.is_dir() {
                    let (copied, failed) = migrate_home_folder_contents(&prev_pb, &pb);
                    crate::log!(
                        "library",
                        "set_home_folder: migrated {copied} file(s) from \"{}\" to \"{}\" ({failed} failed)",
                        prev_pb.display(),
                        pb.display(),
                    );
                }
            }
            crate::log!("library", "set_home_folder → {p}");
            let conn = db.lock();
            crate::library::db::set_setting(&conn, HOME_FOLDER_PATH_KEY, p)?;
            // Bootstrap the share-side structure. We DO NOT yet move the
            // poster cache here — that copy happens in Phase 2 when the
            // Host actually starts serving from the home folder. Phase 1
            // just creates empty scaffolding so users browsing the share
            // see something coherent.
            let token = crate::library::db::get_setting(
                &conn,
                HOST_AUTH_TOKEN_KEY,
            )?;
            drop(conn);
            if let Err(e) = bootstrap_home_folder(&pb, token.as_deref()) {
                // Bootstrap failure is non-fatal — log and continue. User
                // can still SEE the path is set and we'll retry on next
                // launch. Most common cause: SMB perms or a momentarily
                // unreachable share.
                crate::log!(
                    "library",
                    "set_home_folder: bootstrap of \"{}\" failed: {e} (path saved anyway, will retry)",
                    pb.display()
                );
            }
            // If the Host server is already running, refresh the
            // discovery file in the new home folder so Clients can
            // find us there. Best-effort; uses LAN IP detection.
            if supervisor.is_running() {
                let lan = host_server::detect_lan_ip();
                if let Err(e) =
                    host_server::write_discovery_file(&pb, &lan, DEFAULT_HOST_PORT)
                {
                    crate::log!(
                        "library:host",
                        "set_home_folder: discovery file refresh failed: {e}"
                    );
                }
            }
            Ok(())
        }
    }
}

/// Companion to library_set_home_folder for the 'Pick library marker
/// file...' flow on a second device. The user navigates a file picker
/// to the .fvplibrary (or library-sync.db, or really any file living
/// inside an FVP home folder), and we resolve the parent directory
/// + validate that it looks like an FVP home + set it. Saves the
/// user from having to know the exact subdirectory name on a NAS
/// with many siblings.
///
/// Validation: the parent dir must contain AT LEAST one of:
///   - library.fvplibrary (the marker file we wrote for them)
///   - library-sync.db (sync-mode mirror, written by the Host or
///     by this device once it pushes)
///   - host-discovery.json (written by bootstrap_home_folder, so
///     any FVP-initialized folder will have it)
/// Any of those three is enough proof that the picked file is inside
/// an FVP-managed folder. If none are present we return an error so
/// the user doesn't accidentally set their entire Movies tree as the
/// home folder.
#[tauri::command(async)]
pub fn library_set_home_folder_from_marker(
    db: State<'_, LibraryDb>,
    supervisor: State<'_, HostSupervisor>,
    file_path: String,
) -> Result<String, String> {
    let file = std::path::Path::new(&file_path);
    let parent = file
        .parent()
        .ok_or_else(|| {
            "That file has no parent directory — pick a marker file that lives in the library home folder.".to_string()
        })?;
    let marker_present = parent.join("library.fvplibrary").exists()
        || parent.join("library-sync.db").exists()
        || parent.join("host-discovery.json").exists();
    if !marker_present {
        return Err(format!(
            "\"{}\" doesn't look like an FVP library home folder (no library.fvplibrary / library-sync.db / host-discovery.json found alongside the file you picked). Make sure you're picking a file INSIDE the home folder, not the home folder itself.",
            parent.display()
        ));
    }
    let parent_str = parent.to_string_lossy().to_string();
    library_set_home_folder(db, supervisor, Some(parent_str.clone()))?;
    crate::log!(
        "library",
        "set_home_folder_from_marker: resolved \"{}\" → home=\"{}\"",
        file_path,
        parent_str
    );
    Ok(parent_str)
}

#[derive(Debug, serde::Serialize)]
pub struct ShareCandidate {
    pub path: String,
    /// True if a quick probe found at least one video file within
    /// `dir` or its first level of subdirs. Frontend pre-selects these.
    pub looks_like_media: bool,
}

#[derive(Debug, serde::Serialize)]
pub struct ShareScanResult {
    /// Echoed back so the frontend can render "Watch the home folder?".
    pub home_path: String,
    /// `\\server\share` if `home_path` lives on a UNC share, else null.
    /// We don't probe local drive letters because C:\ on Device #1 is
    /// not the same C:\ on Device #2 — auto-suggesting them would create
    /// dead watched_folders.
    pub share_root: Option<String>,
    /// Sibling dirs at `share_root` that aren't already watched.
    /// Empty if `share_root` is null or read_dir failed.
    pub candidates: Vec<ShareCandidate>,
    /// True if `home_path` is itself already in watched_folders. UI uses
    /// this to hide the "watch home folder" checkbox when redundant.
    pub home_already_watched: bool,
}

/// Pair to the home-folder pick UX: when the user designates a home
/// folder (whether via directory picker or marker file), the frontend
/// calls this to learn (a) whether the home folder is on a UNC share
/// (b) which sibling dirs at that share root are NOT already watched
/// and look like they hold videos. Result drives a confirm modal that
/// offers to add the home folder + selected siblings to watched_folders.
///
/// Pure read-only — does NOT mutate watched_folders. The frontend calls
/// `library_add_folder` for each user-confirmed path.
#[tauri::command(async)]
pub fn library_scan_share_for_watchable_dirs(
    db: State<'_, LibraryDb>,
    home: String,
) -> Result<ShareScanResult, String> {
    let home_pb = std::path::PathBuf::from(&home);
    let share_root = detect_unc_share_root(&home_pb);

    let existing_norm: Vec<String> = {
        let conn = db.lock();
        conn.prepare("SELECT path FROM watched_folders")
            .and_then(|mut stmt| {
                stmt.query_map([], |r| r.get::<_, String>(0))
                    .and_then(|it| it.collect::<Result<Vec<_>, _>>())
            })
            .unwrap_or_default()
            .into_iter()
            .map(|p| normalize_path_for_compare(&p))
            .collect()
    };

    let home_norm = normalize_path_for_compare(&home);
    let home_already_watched = existing_norm.iter().any(|e| e == &home_norm);

    let mut candidates: Vec<ShareCandidate> = Vec::new();
    if let Some(root) = share_root.as_ref() {
        if let Ok(entries) = std::fs::read_dir(root) {
            for entry in entries.flatten() {
                let p = entry.path();
                let Ok(meta) = entry.metadata() else { continue };
                if !meta.is_dir() {
                    continue;
                }
                let Some(name) = p.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if name.starts_with('.')
                    || name.starts_with('$')
                    || name.eq_ignore_ascii_case("System Volume Information")
                    || name.eq_ignore_ascii_case("RECYCLE.BIN")
                    || name.eq_ignore_ascii_case("$RECYCLE.BIN")
                {
                    continue;
                }
                let p_norm = normalize_path_for_compare(&p.to_string_lossy());
                if p_norm == home_norm {
                    continue;
                }
                if existing_norm.iter().any(|e| {
                    e == &p_norm
                        || p_norm.starts_with(&format!("{e}/"))
                        || e.starts_with(&format!("{p_norm}/"))
                }) {
                    continue;
                }
                let looks = looks_like_media_dir(&p);
                candidates.push(ShareCandidate {
                    path: p.to_string_lossy().into_owned(),
                    looks_like_media: looks,
                });
            }
        }
    }

    // Stable order: media-looking dirs first, then alpha.
    candidates.sort_by(|a, b| {
        b.looks_like_media
            .cmp(&a.looks_like_media)
            .then_with(|| a.path.to_lowercase().cmp(&b.path.to_lowercase()))
    });

    crate::log!(
        "library",
        "scan_share_for_watchable_dirs: home=\"{home}\" share_root={:?} candidates={} (media={})",
        share_root,
        candidates.len(),
        candidates.iter().filter(|c| c.looks_like_media).count(),
    );

    Ok(ShareScanResult {
        home_path: home,
        share_root: share_root.map(|p| p.to_string_lossy().into_owned()),
        candidates,
        home_already_watched,
    })
}

fn normalize_path_for_compare(p: &str) -> String {
    p.replace('\\', "/").trim_end_matches('/').to_lowercase()
}

/// Extract `\\server\share` from a UNC path. Returns None for local
/// drive paths (C:\, D:\) and any non-UNC input — drive letters mean
/// different things on different devices, so we never auto-suggest
/// siblings on local drives.
fn detect_unc_share_root(p: &std::path::Path) -> Option<std::path::PathBuf> {
    let s = p.to_string_lossy().replace('/', "\\");
    if !s.starts_with("\\\\") {
        return None;
    }
    let trimmed = &s[2..];
    let mut parts = trimmed.splitn(3, '\\');
    let server = parts.next()?;
    let share = parts.next()?;
    if server.is_empty() || share.is_empty() {
        return None;
    }
    Some(std::path::PathBuf::from(format!("\\\\{server}\\{share}")))
}

/// Cheap heuristic — does this dir contain at least one video file
/// within 1 level? Probes at most 64 immediate entries and, for each
/// subdir, the first 16 entries inside. Bails on first hit. Designed
/// to be fast on SMB shares; will MISS deeply nested media trees, but
/// the frontend lets the user check additional dirs anyway.
fn looks_like_media_dir(dir: &std::path::Path) -> bool {
    const VIDEO_EXTS: &[&str] = &[
        "mp4", "mkv", "avi", "mov", "wmv", "webm", "m4v", "ts", "flv", "mpg",
        "mpeg", "m2ts", "vob", "ogv", "3gp",
    ];
    fn is_video(p: &std::path::Path) -> bool {
        p.extension()
            .and_then(|e| e.to_str())
            .map(|e| VIDEO_EXTS.contains(&e.to_lowercase().as_str()))
            .unwrap_or(false)
            && crate::library::index::passes_content_check(p)
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return false;
    };
    let mut probes = 0usize;
    for entry in entries.flatten() {
        probes += 1;
        if probes > 64 {
            break;
        }
        let p = entry.path();
        if is_video(&p) {
            return true;
        }
        if entry.metadata().map(|m| m.is_dir()).unwrap_or(false) {
            if let Ok(sub_entries) = std::fs::read_dir(&p) {
                for (i, sub) in sub_entries.flatten().enumerate() {
                    if i >= 16 {
                        break;
                    }
                    if is_video(&sub.path()) {
                        return true;
                    }
                }
            }
        }
    }
    false
}

/// Client mode only: address of the Host to talk to (Phase 2 wiring).
/// Phase 1 stores it; no networking happens yet.
#[tauri::command(async)]
pub fn library_set_host_address(
    db: State<'_, LibraryDb>,
    address: Option<String>,
) -> Result<(), String> {
    let conn = db.lock();
    match address.as_deref() {
        None => {
            crate::log!("library", "set_host_address → cleared");
            conn.execute(
                "DELETE FROM library_settings WHERE key = ?1",
                params![HOST_ADDRESS_KEY],
            )
            .map_err(|e| format!("clear host address: {e}"))?;
        }
        Some(addr) => {
            // Light validation — must be http[s]://host[:port].
            if !addr.starts_with("http://") && !addr.starts_with("https://") {
                return Err(
                    "Host address must start with http:// or https://".into(),
                );
            }
            crate::log!("library", "set_host_address → {addr}");
            crate::library::db::set_setting(&conn, HOST_ADDRESS_KEY, addr)?;
        }
    }
    Ok(())
}

/// Mint a NEW auth token and rotate the existing one. Invalidates any
/// Clients currently using the old token (they'll see 401 + need to
/// re-read it from the home folder). Returns the new token so the UI
/// can show it without an extra round-trip. When the Host server is
/// running, this also restarts it with the new token so the old one
/// stops working immediately.
#[tauri::command(async)]
pub fn library_rotate_auth_token(
    db: State<'_, LibraryDb>,
    supervisor: State<'_, HostSupervisor>,
    app: AppHandle,
) -> Result<String, String> {
    let tok = mint_auth_token();
    let (mode, home) = {
        let conn = db.lock();
        crate::library::db::set_setting(&conn, HOST_AUTH_TOKEN_KEY, &tok)?;
        let mode = crate::library::db::get_setting(&conn, LIBRARY_MODE_KEY)?;
        let home = crate::library::db::get_setting(&conn, HOME_FOLDER_PATH_KEY)?;
        (mode, home)
    };
    // Push the rotated token into the home folder's auth file too so
    // Clients pick it up. Skip silently if no home folder set yet —
    // user wants to rotate before designating a home.
    if let Some(p) = &home {
        let path = std::path::PathBuf::from(p);
        if let Err(e) = write_auth_token_file(&path, &tok) {
            crate::log!(
                "library",
                "rotate_auth_token: wrote DB but failed to push to home folder: {e}"
            );
        }
    }
    // Bounce the server so connections using the old token start
    // failing 401 immediately.
    if mode.as_deref() == Some("host") {
        crate::log!(
            "library:host",
            "rotate_auth_token: bouncing server with new token"
        );
        tear_down(&supervisor);
        // Give the previous axum task a moment to drain + release the
        // TCP socket before binding again on the same port. Without
        // this the bind can race and fail with EADDRINUSE, leaving the
        // Host silently down until next launch.
        std::thread::sleep(std::time::Duration::from_millis(250));
        bring_up(&db, &supervisor, &tok, home.as_deref(), &app);
    }
    crate::log!("library", "rotate_auth_token: minted new token (len={})", tok.len());
    Ok(tok)
}

/// Host: turn the optional read-only device key on or off. On mints a
/// key if there isn't one (keeps an existing one); off deletes it so it
/// stops working immediately. The key lives in the DB only — never in the
/// home folder. Returns the key now in force (None when off).
#[tauri::command(async)]
pub fn library_set_readonly_key_enabled(
    db: State<'_, LibraryDb>,
    enabled: bool,
) -> Result<Option<String>, String> {
    let conn = db.lock();
    let key = if enabled {
        match crate::library::db::get_setting(&conn, HOST_READONLY_TOKEN_KEY)? {
            Some(k) if !k.is_empty() => Some(k),
            _ => {
                let k = mint_auth_token();
                crate::library::db::set_setting(&conn, HOST_READONLY_TOKEN_KEY, &k)?;
                Some(k)
            }
        }
    } else {
        conn.execute(
            "DELETE FROM library_settings WHERE key = ?1",
            params![HOST_READONLY_TOKEN_KEY],
        )
        .map_err(|e| format!("clear read-only key: {e}"))?;
        None
    };
    drop(conn);
    host_server::set_readonly_token(key.clone());
    crate::log!("library:host", "read-only device key → {}", if enabled { "on" } else { "off" });
    Ok(key)
}

/// Host: replace the read-only device key with a fresh one. The old key
/// stops working immediately. Errors when the option is off.
#[tauri::command(async)]
pub fn library_regenerate_readonly_key(db: State<'_, LibraryDb>) -> Result<String, String> {
    let conn = db.lock();
    if crate::library::db::get_setting(&conn, HOST_READONLY_TOKEN_KEY)?.is_none() {
        return Err("The read-only device key is off. Turn it on first.".into());
    }
    let k = mint_auth_token();
    crate::library::db::set_setting(&conn, HOST_READONLY_TOKEN_KEY, &k)?;
    drop(conn);
    host_server::set_readonly_token(Some(k.clone()));
    crate::log!("library:host", "read-only device key regenerated");
    Ok(k)
}

/// Client: set (or clear with None / empty) a manually entered device
/// key. When set it overrides the `auth-token` read from the home folder.
#[tauri::command(async)]
pub fn library_set_client_device_key(
    db: State<'_, LibraryDb>,
    key: Option<String>,
) -> Result<(), String> {
    let key = key.map(|k| k.trim().to_string()).filter(|k| !k.is_empty());
    let conn = db.lock();
    match key {
        None => {
            conn.execute(
                "DELETE FROM library_settings WHERE key = ?1",
                params![CLIENT_DEVICE_KEY_KEY],
            )
            .map_err(|e| format!("clear device key: {e}"))?;
            crate::log!("library", "client device key → cleared");
        }
        Some(k) => {
            if k.len() != 64 || !k.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err("A device key is 64 characters, 0-9 and a-f. Copy it from the Host's Settings.".into());
            }
            crate::library::db::set_setting(&conn, CLIENT_DEVICE_KEY_KEY, &k.to_ascii_lowercase())?;
            crate::log!("library", "client device key → set (len={})", k.len());
        }
    }
    Ok(())
}

/// Status of the local Host HTTP server. UI uses this to show "Host is
/// running on 192.168.x.y:42171" in Settings. Cheap call — no DB
/// access, just inspects the supervisor.
#[derive(serde::Serialize)]
pub struct HostServerStatus {
    pub running: bool,
    pub bound_address: Option<String>, // "0.0.0.0:42171"
    pub lan_ip: String,                // best-effort, what Clients should use
    pub port: u16,
    pub protocol_version: u32,
}

#[tauri::command(async)]
pub fn library_host_server_status(
    supervisor: State<'_, HostSupervisor>,
) -> Result<HostServerStatus, String> {
    let (running, bound) = {
        let g = supervisor.inner.lock().map_err(|e| format!("lock: {e}"))?;
        match g.as_ref() {
            Some(h) => (true, Some(h.addr().to_string())),
            None => (false, None),
        }
    };
    Ok(HostServerStatus {
        running,
        bound_address: bound,
        lan_ip: host_server::detect_lan_ip(),
        port: DEFAULT_HOST_PORT,
        protocol_version: host_server::PROTOCOL_VERSION,
    })
}

/// Hit GET /v1/health on the given Host URL and report what came back.
/// Used by the Client-side Settings UI to confirm the URL is reachable
/// before we commit to talking to it for real library operations.
///
/// Token is optional here because /v1/health is unauthenticated by
/// design — we want a Client to be able to verify reachability before
/// it has its token sorted out. When a token IS provided, we also
/// hit one auth-protected endpoint (`/v1/ipc/list_folders`) so the
/// user gets feedback like "reachable but auth failed" in one click.
#[derive(serde::Serialize)]
pub struct HostConnectionTestResult {
    pub reachable: bool,
    pub authenticated: Option<bool>,    // None = wasn't tested
    pub product: Option<String>,
    pub fvp_version: Option<String>,
    pub protocol: Option<u32>,
    pub elapsed_ms: u64,
    pub error: Option<String>,
}

#[tauri::command(async)]
pub fn library_test_host_connection(
    url: String,
    token: Option<String>,
) -> Result<HostConnectionTestResult, String> {
    let started = std::time::Instant::now();
    let trimmed = url.trim_end_matches('/').to_string();
    let health_url = format!("{trimmed}/v1/health");
    crate::log!("library:host", "test_host_connection: GET {health_url}");
    let health_resp = ureq::get(&health_url)
        .timeout(std::time::Duration::from_secs(4))
        .call();
    let elapsed_ms = started.elapsed().as_millis() as u64;

    match health_resp {
        Ok(resp) => {
            let body: serde_json::Value = resp
                .into_json()
                .unwrap_or_else(|_| serde_json::json!({}));
            let product = body
                .get("product")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let fvp_version = body
                .get("fvp_version")
                .and_then(|v| v.as_str())
                .map(|s| s.to_string());
            let protocol = body.get("protocol").and_then(|v| v.as_u64()).map(|n| n as u32);

            // If a token was supplied, also try one auth'd request so
            // we can report "reachable but bad token".
            let authenticated = if let Some(tok) = token {
                let ipc_url = format!("{trimmed}/v1/ipc/list_folders");
                let r = ureq::post(&ipc_url)
                    .timeout(std::time::Duration::from_secs(4))
                    .set("X-FVP-Auth", &tok)
                    .send_string("{}");
                let ok = match r {
                    Ok(_) => true,
                    Err(ureq::Error::Status(401, _)) => false,
                    Err(ureq::Error::Status(403, _)) => false,
                    Err(_) => false,
                };
                Some(ok)
            } else {
                None
            };
            crate::log!(
                "library:host",
                "test_host_connection: reachable in {elapsed_ms}ms, auth_ok={:?}",
                authenticated
            );
            Ok(HostConnectionTestResult {
                reachable: true,
                authenticated,
                product,
                fvp_version,
                protocol,
                elapsed_ms,
                error: None,
            })
        }
        Err(e) => {
            crate::log!(
                "library:host",
                "test_host_connection: unreachable: {e}"
            );
            Ok(HostConnectionTestResult {
                reachable: false,
                authenticated: None,
                product: None,
                fvp_version: None,
                protocol: None,
                elapsed_ms,
                error: Some(e.to_string()),
            })
        }
    }
}

/// Full diagnostic of the home folder + discovery state. Used by the
/// lockout overlay and Settings panel to give the user a CLEAR
/// explanation of what's wrong — distinguishing "folder unreachable"
/// from "folder reachable but no Host has registered yet" from
/// "everything's fine, Host is just offline."
#[derive(serde::Serialize)]
pub struct HomeFolderDiagnosis {
    pub home_folder_set: bool,
    pub home_folder_path: Option<String>,
    pub home_folder_reachable: bool,
    pub discovery_file_exists: bool,
    /// True when the file exists but is the bootstrap placeholder
    /// (host field is null/empty). Indicates the folder was set up
    /// but no Host has registered yet.
    pub discovery_file_is_placeholder: bool,
    pub auth_token_file_exists: bool,
    pub auth_token_nonempty: bool,
    pub host_address: Option<String>,
    /// Human-readable summary of what's wrong (or "ok"). Safe to
    /// display directly in the UI.
    pub summary: String,
    /// Machine-readable action tag for the UI to gate buttons on.
    /// One of: "ready" | "fix_home_folder" | "become_host" |
    /// "wait_for_host" | "set_home_folder".
    pub suggested_action: String,
}

#[tauri::command(async)]
pub fn library_diagnose_home_folder(
    db: State<'_, LibraryDb>,
) -> Result<HomeFolderDiagnosis, String> {
    let home: Option<String> = {
        let conn = db.lock();
        crate::library::db::get_setting(&conn, HOME_FOLDER_PATH_KEY)?
    };
    let Some(home_str) = home else {
        return Ok(HomeFolderDiagnosis {
            home_folder_set: false,
            home_folder_path: None,
            home_folder_reachable: false,
            discovery_file_exists: false,
            discovery_file_is_placeholder: false,
            auth_token_file_exists: false,
            auth_token_nonempty: false,
            host_address: None,
            summary: "No home folder set yet. Pick one in Settings to enable sharing.".into(),
            suggested_action: "set_home_folder".into(),
        });
    };
    let home = std::path::Path::new(&home_str);
    let reachable = home.is_dir();
    if !reachable {
        return Ok(HomeFolderDiagnosis {
            home_folder_set: true,
            home_folder_path: Some(home_str.clone()),
            home_folder_reachable: false,
            discovery_file_exists: false,
            discovery_file_is_placeholder: false,
            auth_token_file_exists: false,
            auth_token_nonempty: false,
            host_address: None,
            summary: format!(
                "Home folder is set but not reachable right now: {home_str}. Check that the network share is mounted."
            ),
            suggested_action: "fix_home_folder".into(),
        });
    }
    let disc_path = home.join("host-discovery.json");
    let token_path = home.join("auth-token");
    let disc_exists = disc_path.is_file();
    let token_exists = token_path.is_file();
    let token_content = std::fs::read_to_string(&token_path)
        .map(|s| s.trim().to_string())
        .unwrap_or_default();
    let token_nonempty = !token_content.is_empty();
    let (is_placeholder, host_address) = if disc_exists {
        match std::fs::read(&disc_path) {
            Ok(bytes) => match serde_json::from_slice::<serde_json::Value>(&bytes) {
                Ok(v) => {
                    let host = v.get("host").and_then(|h| h.as_str()).unwrap_or("");
                    let port = v
                        .get("port")
                        .and_then(|p| p.as_u64())
                        .unwrap_or(crate::library::host_server::DEFAULT_HOST_PORT as u64)
                        as u16;
                    let is_ph = host.is_empty();
                    let addr = if is_ph {
                        None
                    } else {
                        Some(format!("http://{host}:{port}"))
                    };
                    (is_ph, addr)
                }
                Err(_) => (true, None),
            },
            Err(_) => (true, None),
        }
    } else {
        (false, None)
    };
    let (summary, action) = if !disc_exists && !token_exists {
        (
            "Home folder is reachable, but no FVP install has registered as Host here yet. Either run THIS device as Host, or set up another device as Host pointing at the same folder.".to_string(),
            "become_host".to_string(),
        )
    } else if is_placeholder || !token_nonempty {
        (
            "Home folder is reachable, but it only contains the empty placeholder — no FVP install has successfully registered as Host yet. Switch this device to Host to register it, or wait for another device to start its Host server.".to_string(),
            "become_host".to_string(),
        )
    } else if !host_address.as_deref().map(|s| s.is_empty()).unwrap_or(true) {
        (
            format!("Home folder + Host info found. Host should be at {}.", host_address.as_deref().unwrap_or("?")),
            "ready".to_string(),
        )
    } else {
        (
            "Home folder is reachable but the discovery file is malformed. Try clicking 'Switch this machine to Host' to write a fresh one.".to_string(),
            "become_host".to_string(),
        )
    };
    Ok(HomeFolderDiagnosis {
        home_folder_set: true,
        home_folder_path: Some(home_str),
        home_folder_reachable: true,
        discovery_file_exists: disc_exists,
        discovery_file_is_placeholder: is_placeholder,
        auth_token_file_exists: token_exists,
        auth_token_nonempty: token_nonempty,
        host_address,
        summary,
        suggested_action: action,
    })
}

/// Auto-discovery for Client mode: read `host-discovery.json` +
/// `auth-token` from the configured home folder and return a usable
/// endpoint Clients can dial without typing anything. Returns None
/// when no home folder is set or the discovery file is missing /
/// malformed (so the UI can fall back to manual entry).
#[derive(serde::Serialize)]
pub struct HomeDiscoverySnapshot {
    pub host_url: String,    // e.g. "http://192.168.1.7:42171"
    pub token: String,
    pub fvp_version: Option<String>,
    pub protocol: Option<u32>,
    pub updated_at: Option<i64>,
}

#[tauri::command(async)]
pub fn library_read_home_discovery(
    db: State<'_, LibraryDb>,
) -> Result<Option<HomeDiscoverySnapshot>, String> {
    let (home, device_key) = {
        let conn = db.lock();
        (
            crate::library::db::get_setting(&conn, HOME_FOLDER_PATH_KEY)?,
            // A manually entered device key (e.g. a read-only key) wins
            // over the home folder's `auth-token`.
            crate::library::db::get_setting(&conn, CLIENT_DEVICE_KEY_KEY)?
                .filter(|k| !k.is_empty()),
        )
    };
    let Some(home_str) = home else {
        return Ok(None);
    };
    let home = std::path::Path::new(&home_str);
    if !home.is_dir() {
        crate::log!(
            "library:host",
            "read_home_discovery: home folder unreachable at {home_str}"
        );
        return Ok(None);
    }
    let disc_path = home.join("host-discovery.json");
    let token_path = home.join("auth-token");
    let disc_bytes = match std::fs::read(&disc_path) {
        Ok(b) => b,
        Err(e) => {
            crate::log!(
                "library:host",
                "read_home_discovery: missing/unreadable host-discovery.json: {e}"
            );
            return Ok(None);
        }
    };
    let token = match device_key {
        Some(k) => k,
        None => match std::fs::read_to_string(&token_path) {
            Ok(s) => s.trim().to_string(),
            Err(e) => {
                crate::log!(
                    "library:host",
                    "read_home_discovery: missing/unreadable auth-token: {e}"
                );
                return Ok(None);
            }
        },
    };
    let disc: serde_json::Value =
        serde_json::from_slice(&disc_bytes).map_err(|e| format!("parse discovery: {e}"))?;
    let host = disc.get("host").and_then(|v| v.as_str()).unwrap_or("");
    let port = disc
        .get("port")
        .and_then(|v| v.as_u64())
        .unwrap_or(crate::library::host_server::DEFAULT_HOST_PORT as u64) as u16;
    if host.is_empty() || token.is_empty() {
        // Don't spam the log every call (Settings + lockout retry +
        // banner reloads can fire this many times a second). The
        // `library_diagnose_home_folder` command is the
        // user-friendly path; this is just the boolean-ish helper.
        return Ok(None);
    }
    Ok(Some(HomeDiscoverySnapshot {
        host_url: format!("http://{host}:{port}"),
        token,
        fvp_version: disc
            .get("fvp_version")
            .and_then(|v| v.as_str())
            .map(|s| s.to_string()),
        protocol: disc
            .get("protocol")
            .and_then(|v| v.as_u64())
            .map(|n| n as u32),
        updated_at: disc.get("updated_at").and_then(|v| v.as_i64()),
    }))
}

// ── Sync mode commands ───────────────────────────────────────────────

#[tauri::command(async)]
pub fn library_sync_status(
    db: State<'_, LibraryDb>,
) -> Result<crate::library::sync::SyncStatus, String> {
    Ok(crate::library::sync::read_full_status(&db))
}

#[tauri::command(async)]
pub fn library_sync_push_now(
    db: State<'_, LibraryDb>,
) -> Result<String, String> {
    let p = crate::library::sync::force_push(&db)?;
    Ok(p.to_string_lossy().into_owned())
}

/// True once this session found the shared library changed by another
/// device while this PC had unsynced changes (`library-sync-conflict`).
/// Lets the banner reappear after a window reload. No I/O.
#[tauri::command]
pub fn library_sync_conflict() -> bool {
    crate::library::sync::conflict_notified()
}

/// Force a pull from the share. Used for recovery when a fresh device
/// accidentally pushed its empty DB over a populated share (pre-guard
/// bug) — gives the user a button to re-pull on next launch instead
/// of waiting for the share to drift newer organically.
#[tauri::command(async)]
pub fn library_sync_pull_now(
    db: State<'_, LibraryDb>,
) -> Result<String, String> {
    let p = crate::library::sync::force_pull(&db)?;
    Ok(p.to_string_lossy().into_owned())
}

#[tauri::command(async)]
pub fn library_sync_set_cadence(
    db: State<'_, LibraryDb>,
    minutes: i64,
) -> Result<(), String> {
    crate::log!("library:sync", "set_cadence_minutes → {minutes}");
    crate::library::sync::set_cadence_minutes(&db, minutes)
}

// ── First-run wizard state ───────────────────────────────────────────

#[tauri::command(async)]
pub fn library_first_run_status(
    db: State<'_, LibraryDb>,
) -> Result<bool, String> {
    let conn = db.lock();
    let done = crate::library::db::get_setting(&conn, FIRST_RUN_WIZARD_KEY)?
        .as_deref()
        == Some("1");
    Ok(done)
}

#[tauri::command(async)]
pub fn library_first_run_complete(
    db: State<'_, LibraryDb>,
) -> Result<(), String> {
    crate::log!("library", "first_run_wizard: marked complete");
    let conn = db.lock();
    crate::library::db::set_setting(&conn, FIRST_RUN_WIZARD_KEY, "1")
}

// ── Snapshot backup commands ─────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct SnapshotStatus {
    pub enabled: bool,
    pub keep_count: i64,
    pub cadence_days: i64,
    pub last_at: i64,
    pub effective_dir: String,
    pub entries: Vec<crate::library::snapshot::SnapshotEntry>,
}

#[tauri::command(async)]
pub fn library_snapshot_status(
    db: State<'_, LibraryDb>,
) -> Result<SnapshotStatus, String> {
    let (enabled, keep_count, cadence_days, last_at) =
        crate::library::snapshot::read_status(&db);
    let entries = crate::library::snapshot::list_snapshots(&db);
    let effective_dir = crate::library::snapshot::effective_snapshot_dir(&db)
        .to_string_lossy()
        .into_owned();
    Ok(SnapshotStatus {
        enabled,
        keep_count,
        cadence_days,
        last_at,
        effective_dir,
        entries,
    })
}

#[tauri::command(async)]
pub fn library_snapshot_set_enabled(
    db: State<'_, LibraryDb>,
    enabled: bool,
) -> Result<(), String> {
    crate::log!("library:snapshot", "set_enabled → {enabled}");
    crate::library::snapshot::set_enabled(&db, enabled)
}

#[tauri::command(async)]
pub fn library_snapshot_set_keep_count(
    db: State<'_, LibraryDb>,
    count: i64,
) -> Result<(), String> {
    crate::log!("library:snapshot", "set_keep_count → {count}");
    crate::library::snapshot::set_keep_count(&db, count)
}

#[tauri::command(async)]
pub fn library_snapshot_set_cadence_days(
    db: State<'_, LibraryDb>,
    days: i64,
) -> Result<(), String> {
    crate::log!("library:snapshot", "set_cadence_days → {days}");
    crate::library::snapshot::set_cadence_days(&db, days)
}

#[tauri::command(async)]
pub fn library_snapshot_take_now(
    db: State<'_, LibraryDb>,
) -> Result<String, String> {
    crate::log!("library:snapshot", "take_now (user-triggered)");
    let p = crate::library::snapshot::force_snapshot(&db)?;
    Ok(p.to_string_lossy().into_owned())
}

#[tauri::command(async)]
pub fn library_snapshot_reveal_dir(
    db: State<'_, LibraryDb>,
    app: tauri::AppHandle,
) -> Result<(), String> {
    let dir = crate::library::snapshot::effective_snapshot_dir(&db);
    if !dir.exists() {
        std::fs::create_dir_all(&dir).map_err(|e| format!("create: {e}"))?;
    }
    library_reveal_in_explorer(db, app, dir.to_string_lossy().into_owned())
}

/// Schedule a restore-from-snapshot for the NEXT app launch. The user
/// has to restart FVP for the restore to complete (the live SQLite
/// handle prevents a hot swap). On next launch, the boot sequence
/// stashes the current DB as `library-pre-restore-<timestamp>.db` then
/// copies the snapshot over `library.db`.
#[tauri::command(async)]
pub fn library_snapshot_schedule_restore(
    db: State<'_, LibraryDb>,
    snapshot_path: String,
) -> Result<(), String> {
    crate::log!(
        "library:snapshot",
        "schedule_restore from \"{snapshot_path}\""
    );
    let p = std::path::PathBuf::from(&snapshot_path);
    crate::library::snapshot::schedule_restore(&db, &p)
}

fn mint_auth_token() -> String {
    // 32 random bytes → 64-char hex. Source: getrandom via rand 0.8.
    // We already pull rand in for fingerprint shuffles so no new dep.
    use rand::RngCore;
    let mut bytes = [0u8; 32];
    rand::thread_rng().fill_bytes(&mut bytes);
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

fn write_auth_token_file(
    home: &std::path::Path,
    token: &str,
) -> std::io::Result<()> {
    let p = home.join("auth-token");
    std::fs::write(p, token.as_bytes())
}

/// Best-effort copy of the home folder's user-data contents from old
/// to new. Skips the discovery + token files (the new bootstrap step
/// rewrites those with fresh values). Returns (copied, failed) counts.
///
/// **Newer-wins symmetry:** if a file exists at BOTH old and new, we
/// keep whichever has the more recent mtime. This makes the
/// X → Y → X "ping-pong" case work cleanly — any updates that
/// happened while the home was at Y propagate back into X.
///
/// Subdirectories migrated:
///   - `poster-cache/` (TMDb thumbnail blobs)
///   - `snapshots/`    (weekly DB backups; see library::snapshot)
/// Future expansion: shared settings, custom-thumbnail vault, etc.
fn migrate_home_folder_contents(
    old: &std::path::Path,
    new: &std::path::Path,
) -> (u32, u32) {
    let mut copied = 0u32;
    let mut failed = 0u32;
    for subdir in &["poster-cache", "snapshots"] {
        let (c, f) = migrate_subdir(&old.join(subdir), &new.join(subdir));
        copied += c;
        failed += f;
    }
    (copied, failed)
}

fn migrate_subdir(src: &std::path::Path, dst: &std::path::Path) -> (u32, u32) {
    if !src.is_dir() {
        return (0, 0);
    }
    let mut copied = 0u32;
    let mut failed = 0u32;
    if let Err(e) = std::fs::create_dir_all(dst) {
        crate::log!(
            "library",
            "migrate_subdir: create_dir_all \"{}\" failed: {e}",
            dst.display()
        );
        return (0, 1);
    }
    let it = match std::fs::read_dir(src) {
        Ok(i) => i,
        Err(e) => {
            crate::log!(
                "library",
                "migrate_subdir: read_dir \"{}\" failed: {e}",
                src.display()
            );
            return (0, 1);
        }
    };
    for ent in it.flatten() {
        let from = ent.path();
        if !from.is_file() {
            continue;
        }
        let Some(name) = from.file_name() else { continue };
        let to = dst.join(name);
        // Newer-wins: skip copy when the destination is the same or
        // newer than the source. Without this, ping-ponging the home
        // folder X → Y → X would lose updates made at Y.
        let need_copy = match (mtime(&from), mtime(&to)) {
            (Some(src_t), Some(dst_t)) => src_t > dst_t,
            (Some(_), None) => true, // dest missing
            _ => false,              // can't stat source — bail safely
        };
        if !need_copy {
            continue;
        }
        match std::fs::copy(&from, &to) {
            Ok(_) => copied += 1,
            Err(e) => {
                failed += 1;
                crate::log!(
                    "library",
                    "migrate_subdir: copy {} → {} failed: {e}",
                    from.display(),
                    to.display(),
                );
            }
        }
    }
    (copied, failed)
}

fn mtime(p: &std::path::Path) -> Option<std::time::SystemTime> {
    p.metadata().and_then(|m| m.modified()).ok()
}

/// Create / refresh the on-share structure: README.txt, poster-cache/,
/// auth-token file. Idempotent — safe to call repeatedly. Token arg is
/// the token to write (typically the one minted when switching to Host
/// mode); when None we don't touch the existing auth-token file.
fn bootstrap_home_folder(
    home: &std::path::Path,
    token: Option<&str>,
) -> std::io::Result<()> {
    use std::fs;
    fs::create_dir_all(home.join("poster-cache"))?;
    // README so anyone browsing the share knows what they're looking at.
    let readme = "Freedom Video Player — shared library home\n\
                  ===========================================\n\n\
                  This folder is the network home for one or more FVP installs.\n\
                  It holds the shared poster cache, the LAN auth token, and\n\
                  discovery info so other devices can find the Library Host.\n\n\
                  Safe to back up. Do NOT edit files here by hand unless you\n\
                  know what you're doing — FVP rewrites them automatically.\n\n\
                  - poster-cache/      TMDb poster thumbnails (shared by all installs)\n\
                  - auth-token         LAN auth secret for the HTTP API (32-byte hex)\n\
                  - host-discovery.json  Last-known Host address (IP, port, name)\n\
                  - settings.json      Shared FVP settings (TMDb token, library roots)\n";
    fs::write(home.join("README.txt"), readme)?;
    // host-discovery.json placeholder. Phase 2 fills in real data.
    let placeholder = "{\"version\":1,\"host\":null,\"updated_at\":null,\"note\":\"Phase 1: placeholder. The Host writes its IP/port here on launch in Phase 2.\"}";
    let disc = home.join("host-discovery.json");
    if !disc.exists() {
        fs::write(disc, placeholder)?;
    }
    // Library-home marker file. Lets a second device's "Pick library
    // marker file..." flow point at THIS file directly instead of
    // having to find the right subdirectory by name. The file's
    // content is just a small JSON beacon - we don't read anything
    // off it; the existence + filename + parent-dir is the signal.
    // Idempotent: we always overwrite so the `updated_at` reflects
    // the most recent bootstrap.
    let now = now_unix();
    let marker = format!(
        "{{\"marker\":\"freedom-video-player-library\",\"version\":1,\"updated_at\":{now},\"note\":\"Pick this file from another device's FVP Library Settings (Browse > Pick library marker file...) to join this library.\"}}"
    );
    let _ = fs::write(home.join("library.fvplibrary"), marker);
    if let Some(tok) = token {
        write_auth_token_file(home, tok)?;
    }
    crate::log!(
        "library",
        "bootstrap_home_folder: \"{}\" ready (poster-cache/, README.txt, host-discovery.json{})",
        home.display(),
        if token.is_some() { ", auth-token" } else { "" }
    );
    Ok(())
}

#[tauri::command(async)]
pub fn library_set_clock_format(
    db: State<'_, LibraryDb>,
    format: String,
) -> Result<(), String> {
    if format != "12h" && format != "24h" {
        return Err("Format must be '12h' or '24h'.".into());
    }
    let conn = db.lock();
    crate::library::db::set_setting(&conn, CLOCK_FORMAT_KEY, &format)?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_set_delete_default(
    db: State<'_, LibraryDb>,
    default: String,
) -> Result<(), String> {
    if default != "remove" && default != "recycle" {
        return Err("Default must be 'remove' or 'recycle'.".into());
    }
    let conn = db.lock();
    crate::library::db::set_setting(&conn, DELETE_DEFAULT_KEY, &default)?;
    Ok(())
}

#[tauri::command(async)]
pub fn library_set_poster_cache_cap(
    db: State<'_, LibraryDb>,
    cap_bytes: u64,
) -> Result<(), String> {
    let conn = db.lock();
    crate::library::poster_cache::set_cap_bytes(&conn, cap_bytes)?;
    Ok(())
}

// ── Watch tracking ───────────────────────────────────────────────────

/// Outcome of `library_try_refind_file`. Single discriminated union so
/// the frontend can show different toasts depending on what happened.
#[derive(Debug, serde::Serialize)]
#[serde(tag = "kind")]
pub enum RefindResult {
    /// Path still exists on disk; row was already marked present.
    StillPresent,
    /// Path still exists on disk; row was flagged missing — cleared.
    Recovered,
    /// Path is gone but another file row under the same identity is
    /// present on disk. The broken row was DELETED silently so the
    /// library shows the moved/renamed copy as the single entry.
    MergedInto { target_path: String, target_file_id: i64 },
    /// Path is gone, no sibling identity. Walked watched folders and
    /// found a file with the same basename — re-pointed the row at
    /// the new path.
    Rebound { new_path: String },
    /// Path is gone, no sibling, no basename match anywhere watched.
    StillMissing,
}

/// "Try to recover this broken-link row." Called by the click-the-red-X
/// button AND by the right-click "Search for broken filepath" menu
/// item. Single command for both entry points so the UI doesn't have
/// to keep track of which heuristic to run.
///
/// Algorithm:
///   1. stat() the row's path. If it exists → clear is_missing →
///      Recovered (or StillPresent if it was never missing).
///   2. Look for another file row with the same identity_id AND
///      is_missing = 0. If found, delete this row and return
///      MergedInto — silently consolidating the duplicate the user
///      created by moving the file.
///   3. Walk every watched folder for files with the same basename
///      (case-insensitive). If found exactly one match, rewrite the
///      row's path to point at it → Rebound.
///   4. Else StillMissing.
///
/// All branches use ONE SQLite write at most so the call returns
/// quickly even on a slow SMB share. The watched-folder walk in step
/// 3 can be slow; we cap recursion depth + skip recycle-bin folders
/// the same way the indexer does.
#[tauri::command(async)]
pub fn library_try_refind_file(
    db: State<'_, LibraryDb>,
    file_id: i64,
) -> Result<RefindResult, String> {
    try_refind_core(&db, file_id)
}

/// Library-internal entry point for the same logic. The background
/// refind worker uses this so it can call the algorithm without
/// having to go through Tauri's command surface (which requires
/// State<LibraryDb>, only available on the command thread).
pub fn try_refind_core(
    db: &LibraryDb,
    file_id: i64,
) -> Result<RefindResult, String> {
    // 1. Look up the row.
    let (path, identity_id, was_missing): (String, i64, bool) = {
        let conn = db.lock();
        conn.query_row(
            "SELECT path, identity_id, is_missing FROM library_files WHERE id = ?1",
            params![file_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, i64>(1)?,
                    r.get::<_, i64>(2)? != 0,
                ))
            },
        )
        .map_err(|e| format!("lookup file_id {file_id}: {e}"))?
    };
    crate::log!(
        "library",
        "try_refind: file_id={file_id} path={path} (was_missing={was_missing})"
    );
    // Share offline → can't tell anything (and every stat would block
    // ~20 s). Report still-missing without touching the filesystem.
    if !crate::net_share::reachable(&path) {
        return Ok(RefindResult::StillMissing);
    }
    // Step 1: stat the original path.
    if std::path::Path::new(&path).exists() {
        if was_missing {
            let conn = db.lock();
            let _ = conn.execute(
                "UPDATE library_files
                    SET is_missing = 0, missing_since = NULL
                  WHERE id = ?1",
                params![file_id],
            );
            crate::log!(
                "library",
                "try_refind: file_id={file_id} RECOVERED (path now reachable)"
            );
            return Ok(RefindResult::Recovered);
        }
        return Ok(RefindResult::StillPresent);
    }

    // Step 2: look for a sibling row under the same identity that IS
    // present. That's the signature of "user moved/renamed the file
    // and the scanner picked up the new path as a separate row."
    let sibling: Option<(i64, String)> = {
        let conn = db.lock();
        conn.query_row(
            "SELECT id, path FROM library_files
              WHERE identity_id = ?1 AND id != ?2 AND is_missing = 0
              ORDER BY id ASC LIMIT 1",
            params![identity_id, file_id],
            |r| Ok((r.get::<_, i64>(0)?, r.get::<_, String>(1)?)),
        )
        .ok()
    };
    if let Some((target_file_id, target_path)) = sibling {
        // Watch history merges into the sibling (log rows move over,
        // newer progress wins) before the stale row goes.
        {
            let conn = db.lock();
            crate::library::index::merge_file_row_into(&conn, file_id, target_file_id)?;
        }
        crate::log!(
            "library",
            "try_refind: file_id={file_id} MERGED into sibling {target_file_id} at {target_path} (watch history kept)"
        );
        return Ok(RefindResult::MergedInto {
            target_file_id,
            target_path,
        });
    }

    // Step 3: walk watched folders for a same-basename match.
    let needle = std::path::Path::new(&path)
        .file_name()
        .and_then(|s| s.to_str())
        .map(|s| s.to_lowercase());
    let Some(needle) = needle else {
        return Ok(RefindResult::StillMissing);
    };
    let watched: Vec<String> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare("SELECT path FROM watched_folders")
            .map_err(|e| format!("prepare watched: {e}"))?;
        let rows = stmt
            .query_map([], |r| r.get::<_, String>(0))
            .map_err(|e| format!("query watched: {e}"))?;
        let mut out = Vec::new();
        for r in rows.flatten() {
            out.push(r);
        }
        out
    };
    // Same name is not enough: curation keys to the fingerprint, never
    // the path (directive). A candidate must have the row's size AND the
    // identity's cheap fingerprint (head+tail hash, includes size).
    let (row_size, identity_fp): (i64, String) = {
        let conn = db.lock();
        conn.query_row(
            "SELECT f.size_bytes, i.cheap_fingerprint
               FROM library_files f JOIN library_identities i ON i.id = f.identity_id
              WHERE f.id = ?1",
            params![file_id],
            |r| Ok((r.get(0)?, r.get(1)?)),
        )
        .map_err(|e| format!("lookup identity for file_id {file_id}: {e}"))?
    };
    let mut candidates: Vec<String> = Vec::new();
    for root in watched {
        let root_pb = std::path::PathBuf::from(&root);
        if !root_pb.is_dir() {
            continue;
        }
        walk_for_basename(&root_pb, &needle, 0, 8, &mut candidates);
        if candidates.len() >= MAX_REFIND_CANDIDATES {
            break;
        }
    }
    let mut found_path: Option<String> = None;
    for cand in candidates {
        let size_ok = std::fs::metadata(&cand)
            .map(|m| m.len() as i64 == row_size)
            .unwrap_or(false);
        if !size_ok {
            continue;
        }
        // Already another row's path (UNIQUE) — not ours to take.
        let taken = {
            let conn = db.lock();
            conn.query_row(
                "SELECT 1 FROM library_files WHERE path = ?1",
                params![&cand],
                |_| Ok(()),
            )
            .is_ok()
        };
        if taken {
            continue;
        }
        match crate::library::fingerprint::cheap_fingerprint(std::path::Path::new(&cand)) {
            Ok(fp) if fp == identity_fp => {
                found_path = Some(cand);
                break;
            }
            Ok(_) => crate::log!(
                "library",
                "try_refind: file_id={file_id} candidate {cand} has the same name+size but different content — not rebinding"
            ),
            Err(e) => crate::log!("library", "try_refind: fingerprint {cand}: {e}"),
        }
    }
    if let Some(new_path) = found_path {
        let updated = {
            let conn = db.lock();
            conn.execute(
                "UPDATE library_files
                    SET path = ?1, is_missing = 0, missing_since = NULL
                  WHERE id = ?2",
                params![&new_path, file_id],
            )
        };
        match updated {
            Ok(n) if n > 0 => {
                crate::log!(
                    "library",
                    "try_refind: file_id={file_id} REBOUND to {new_path} (size + fingerprint match)"
                );
                return Ok(RefindResult::Rebound { new_path });
            }
            Ok(_) => {}
            Err(e) => crate::log!(
                "library",
                "try_refind: file_id={file_id} rebind to {new_path} FAILED: {e} — left missing"
            ),
        }
        return Ok(RefindResult::StillMissing);
    }
    crate::log!(
        "library",
        "try_refind: file_id={file_id} STILL MISSING (no sibling, no same-name file with matching size+fingerprint in any watched folder)"
    );
    Ok(RefindResult::StillMissing)
}

/// Same-name files looked at per refind (each costs a stat, and a
/// head+tail read when the size matches).
const MAX_REFIND_CANDIDATES: usize = 16;

/// Recursive walk under `dir` looking for a file whose basename
/// matches `needle_lower` (case-insensitive). Skips recycle bins the
/// same way the indexer does. Bounded by `max_depth` so a circular
/// junction can't trap the search.
fn walk_for_basename(
    dir: &std::path::Path,
    needle_lower: &str,
    depth: usize,
    max_depth: usize,
    out: &mut Vec<String>,
) {
    if depth >= max_depth || out.len() >= MAX_REFIND_CANDIDATES {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    let mut subdirs: Vec<std::path::PathBuf> = Vec::new();
    for e in entries.flatten() {
        let p = e.path();
        if let Ok(ft) = e.file_type() {
            if ft.is_dir() {
                if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
                    if crate::library::index::path_is_in_recycle_bin(name) {
                        continue;
                    }
                }
                subdirs.push(p);
                continue;
            }
        }
        if let Some(name) = p.file_name().and_then(|s| s.to_str()) {
            if name.to_lowercase() == needle_lower {
                out.push(p.to_string_lossy().to_string());
                if out.len() >= MAX_REFIND_CANDIDATES {
                    return;
                }
            }
        }
    }
    for sub in subdirs {
        walk_for_basename(&sub, needle_lower, depth + 1, max_depth, out);
    }
}

/// Wipe TMDb-sourced + curated metadata from a library identity,
/// leaving only the basics that can be derived directly from disk:
///   - movie_title is reset to the filename stem (from the first file
///     row under this identity)
///   - duration / resolution / size remain on the file rows (they're
///     re-derived on next play)
///   - all manual override flags are cleared so a future TMDb refresh
///     can repopulate
///
/// Used by the Library right-click "Remove Metadata" action when the
/// user wants a clean slate before re-running auto-fill.
#[tauri::command(async)]
pub fn library_remove_identity_metadata(
    db: State<'_, LibraryDb>,
    identity_id: i64,
) -> Result<(), String> {
    let conn = db.lock();
    // Compute a fallback title from the first file under this identity.
    let fallback_title: Option<String> = conn
        .query_row(
            "SELECT path FROM library_files WHERE identity_id = ?1 ORDER BY id ASC LIMIT 1",
            params![identity_id],
            |r| r.get::<_, String>(0),
        )
        .ok()
        .and_then(|p| {
            std::path::Path::new(&p)
                .file_stem()
                .and_then(|s| s.to_str())
                .map(|s| s.to_string())
        });
    let now = now_unix();
    conn.execute(
        r#"
        UPDATE library_identities
           SET tmdb_id = NULL,
               movie_title = ?2,
               movie_year = NULL,
               movie_director = NULL,
               movie_plot = NULL,
               movie_stars_json = NULL,
               genres_json = NULL,
               mpaa_rating = NULL,
               imdb_id = NULL,
               imdb_rating = NULL,
               poster_url = NULL,
               poster_local_path = NULL,
               custom_thumbnail_path = NULL,
               notes = NULL,
               family_rating = NULL,
               maps_filtered_tier = NULL,
               maps_filtered_summary = NULL,
               maps_unfiltered_tier = NULL,
               maps_unfiltered_summary = NULL,
               manual_title = 0,
               manual_year = 0,
               manual_thumbnail = 0,
               manual_director = 0,
               manual_plot = 0,
               is_3d = 0,
               is_extended = 0,
               is_documentary = 0,
               is_background = 0,
               metadata_user_removed = 1,
               last_updated_at = ?3
         WHERE id = ?1
        "#,
        params![identity_id, fallback_title, now],
    )
    .map_err(|e| format!("remove identity metadata: {e}"))?;
    crate::log!(
        "library",
        "remove_identity_metadata: identity {identity_id} reset to filename '{}'",
        fallback_title.as_deref().unwrap_or("(unknown)")
    );
    Ok(())
}

/// Capture a frame from a random point in the video (between 25% and
/// 75% of total duration) and save it as the identity's album art.
/// Uses a SEPARATE one-shot libmpv instance so the user's main
/// playback (if any) is completely undisturbed. Each invocation picks
/// a fresh random point — re-selecting the menu item produces a
/// different frame.
///
/// Pipeline:
///   1. Pick the first present file under the identity.
///   2. spawn_blocking off the main thread:
///      a. Init a private libmpv with vo=null + ao=null (no audio /
///         video output; we just decode).
///      b. loadfile + poll duration (cap at 8s for slow SMB sources).
///      c. Seek to start + frac*duration where frac ∈ [0.25, 0.75].
///         Use exact seek so we land on a true keyframe-decoded image
///         rather than the previous keyframe (avoids "always grabs
///         the chapter break frame" syndrome).
///      d. Wait for the seek to complete (poll time-pos until it
///         settles near the target — bounded at 4s).
///      e. screenshot-to-file <tempfile> video.
///   3. Hand the temp file to set_custom_thumbnail_core which COPIES
///      it next to every video file under the identity (so the
///      thumb travels with the media) and updates the identity row's
///      custom_thumbnail_path to point at the first copy.
///   4. Delete the original temp grab — set_custom_thumbnail_core
///      already made its own copies.
#[tauri::command]
pub async fn library_generate_thumbnail_from_random_frame(
    db: State<'_, LibraryDb>,
    app: tauri::AppHandle,
    identity_id: i64,
) -> Result<(), String> {
    use tauri::Manager;
    // Snapshot the first present file under this identity.
    let media_path: String = {
        let conn = db.lock();
        conn.query_row(
            "SELECT path FROM library_files
             WHERE identity_id = ?1 AND is_missing = 0
             ORDER BY id ASC LIMIT 1",
            params![identity_id],
            |r| r.get::<_, String>(0),
        )
        .map_err(|e| format!("no present file under identity {identity_id}: {e}"))?
    };
    crate::log!(
        "library",
        "generate_thumbnail: starting for identity {identity_id}, source {media_path}"
    );

    // Resolve the output directory ahead of the blocking thread (Tauri
    // can't be called across a thread::spawn cleanly).
    let cache_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?
        .join("thumb-grabs");
    std::fs::create_dir_all(&cache_dir).map_err(|e| format!("mkdir cache: {e}"))?;
    let ts = chrono::Local::now().format("%Y%m%d%H%M%S%3f").to_string();
    let temp_path = cache_dir.join(format!("grab-{identity_id}-{ts}.jpg"));
    let temp_path_str = temp_path.to_string_lossy().to_string();

    // Pick the random percent UP FRONT so we can pass --start=N% to
    // libmpv directly — no need to load, read duration, then seek.
    // mpv handles the percent-to-seconds calc internally.
    let percent_int = 25 + (rand_unit() * 50.0) as u32;
    let percent_int = percent_int.clamp(25, 74);
    let start_arg = format!("{percent_int}%");
    crate::log!(
        "library",
        "generate_thumbnail: target start={start_arg} (mpv will hr-seek there during loadfile)"
    );

    // Frame grab runs on a blocking thread so the libmpv handle never
    // touches the Tauri async runtime. We use mpv's ENCODING MODE
    // (--frames=1 + --o=file) which is the canonical "extract a still
    // from a video" pipeline — mpv decodes exactly ONE frame at the
    // start position and writes it out, no race between seek
    // completion and screenshot capture. Replaces the older
    // loadfile→seek→screenshot-to-file dance which produced black
    // frames when the screenshot fired before the post-seek decode
    // landed.
    let media_path_inner = media_path.clone();
    let temp_path_inner = temp_path_str.clone();
    let start_inner = start_arg.clone();
    let result: Result<(), String> = tauri::async_runtime::spawn_blocking(move || {
        use libmpv2::Mpv;
        let mpv = Mpv::with_initializer(|init| {
            init.set_option("vo", "null")?;
            init.set_option("ao", "null")?;
            init.set_option("audio", false)?;
            init.set_option("hr-seek", "yes")?;
            // Encoding-mode params: start at our random %, decode
            // exactly one frame, encode as MJPEG into our temp file.
            init.set_option("start", start_inner.as_str())?;
            init.set_option("frames", 1i64)?;
            init.set_option("o", temp_path_inner.as_str())?;
            init.set_option("of", "image2")?;
            init.set_option("ovc", "mjpeg")?;
            // qscale 2..5 are typical for stills; 3 is "very good".
            // strict=-1 (= FF_COMPLIANCE_UNOFFICIAL) is required for
            // sources that decode to full-range YUV (yuvj420p etc.) -
            // many old AVIs and MPEG-4 ASP encodes tag the stream as
            // PC range, and mjpeg refuses to encode them at default
            // strict_std_compliance with:
            //   'Non full-range YUV is non-standard, set
            //    strict_std_compliance to at most unofficial to use it'
            // The encoded JPEG is still valid - it's just that mjpeg's
            // own spec doesn't bless full-range as standard. No
            // downside for our use case (one-off thumbnail still).
            init.set_option("ovcopts", "qscale=3,strict=-1")?;
            Ok(())
        })
        .map_err(|e| format!("libmpv init: {e:?}"))?;
        let _ = mpv.set_property("msg-level", "all=fatal");
        let handle = mpv.ctx.as_ptr();

        fn mpv_run(handle: *mut libmpv2_sys::mpv_handle, args: &[&str]) -> Result<(), String> {
            let cstrs = args
                .iter()
                .map(|s| std::ffi::CString::new(*s))
                .collect::<Result<Vec<_>, _>>()
                .map_err(|e| format!("CString: {e}"))?;
            let mut ptrs: Vec<*const std::os::raw::c_char> =
                cstrs.iter().map(|s| s.as_ptr()).collect();
            ptrs.push(std::ptr::null());
            let code = unsafe { libmpv2_sys::mpv_command(handle, ptrs.as_ptr() as *mut _) };
            if code != 0 {
                return Err(format!("mpv command {args:?} returned {code}"));
            }
            Ok(())
        }

        mpv_run(handle, &["loadfile", &media_path_inner])?;
        // Wait for mpv to finish — frames=1 forces playback-end as
        // soon as the single frame is encoded. Cap at 15s for slow
        // SMB + long demux for codecs that need to scan to find a
        // keyframe near the start position.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(15);
        loop {
            if std::time::Instant::now() >= deadline {
                return Err("encoding-mode timeout (15s) — file may be unsupported or share unresponsive".into());
            }
            let idle: bool = mpv.get_property::<bool>("idle-active").unwrap_or(false);
            if idle {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(80));
        }
        Ok(())
    })
    .await
    .map_err(|e| format!("frame-grab task join: {e}"))?;
    if !temp_path.exists() {
        return Err(format!(
            "screenshot wasn't written to {} — libmpv accepted the command but produced no file",
            temp_path.display()
        ));
    }
    // Hand off to set_custom_thumbnail_core — copies the grab next to
    // every video file under the identity (.fvp-thumb.<ext>) AND
    // updates the identity row's custom_thumbnail_path.
    set_custom_thumbnail_core(&db, identity_id, Some(temp_path_str.clone()))?;
    let _ = std::fs::remove_file(&temp_path);
    crate::log!(
        "library",
        "generate_thumbnail: identity {identity_id} set from random frame at {start_arg}"
    );
    let _ = result;
    Ok(())
}

fn rand_unit() -> f64 {
    use std::time::{SystemTime, UNIX_EPOCH};
    let now = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default();
    let mixed = (now.subsec_nanos() as u64)
        .wrapping_mul(2654435761)
        .wrapping_add(now.as_secs())
        .wrapping_mul(0x9E3779B97F4A7C15);
    (mixed as f64 / u64::MAX as f64).fract().abs()
}

/// Store the actual probed pixel dimensions of a file. Called by
/// the frontend when libmpv has loaded the file and the
/// `video-params/w` / `video-params/h` properties are available.
/// Overwrites filename-tag values (e.g. "1080p") but never clobbers
/// an existing pixel-form value (avoids per-play write churn).
#[tauri::command(async)]
pub fn library_save_actual_resolution(
    db: State<'_, LibraryDb>,
    path: String,
    width: i64,
    height: i64,
) -> Result<bool, String> {
    if width <= 0 || height <= 0 || width > 16384 || height > 16384 {
        return Ok(false);
    }
    let res = format!("{width}x{height}");
    let conn = db.lock();
    // Update both (case-insensitive) path match. Skip if the column
    // already holds a pixel-form value (presence of 'x') so we don't
    // thrash the row on every play of the same file.
    let n = conn
        .execute(
            "UPDATE library_files
                SET resolution = ?1
              WHERE LOWER(path) = LOWER(?2)
                AND (resolution IS NULL
                     OR resolution = ''
                     OR instr(resolution, 'x') = 0
                     OR resolution != ?1)",
            params![&res, &path],
        )
        .map_err(|e| format!("save actual resolution: {e}"))?;
    Ok(n > 0)
}

#[tauri::command(async)]
pub fn library_find_file_by_path(
    db: State<'_, LibraryDb>,
    path: String,
) -> Result<Option<i64>, String> {
    let conn = db.lock();
    // 1. Exact match — the common case, fast (UNIQUE index).
    if let Ok(id) = conn.query_row(
        "SELECT id FROM library_files WHERE path = ?1",
        params![&path],
        |r| r.get::<_, i64>(0),
    ) {
        return Ok(Some(id));
    }
    // 2. Case-insensitive fallback. Windows UNC paths in particular
    //    can come back from the OS with the share name in one case
    //    and from the indexer in another. This second pass handles
    //    that without imposing a per-row TO_LOWER() in the common
    //    path. Returns Ok(None) if nothing matches, Err only on real
    //    SQLite failures.
    conn.query_row(
        "SELECT id FROM library_files WHERE LOWER(path) = LOWER(?1)",
        params![&path],
        |r| r.get::<_, i64>(0),
    )
    .map(Some)
    .or_else(|e| match e {
        rusqlite::Error::QueryReturnedNoRows => Ok(None),
        other => Err(format!("lookup file: {other}")),
    })
}

/// Persist the user's current play position. Called from the Player's
/// throttled progress writer (~every 5 s + on stop). Crossing the 75 %
/// threshold also flips `watched` so the next library refresh shows the
/// row as seen.
#[tauri::command(async)]
pub fn library_set_watch_progress(
    db: State<'_, LibraryDb>,
    file_id: i64,
    progress_ms: i64,
) -> Result<(), String> {
    // Quieter than other commands — fires every 5s during playback, and
    // a constant stream of these would drown out interesting events.
    let now = now_unix();
    let conn = db.lock();
    // Lift the duration lookup into a CTE so the CASE doesn't subquery
    // it twice. Fires every 5s during playback — worth the cleanup.
    conn.execute(
        "WITH d AS (
            SELECT i.duration_ms AS dur
            FROM library_files f
            JOIN library_identities i ON i.id = f.identity_id
            WHERE f.id = ?3
         )
         UPDATE library_files
         SET watch_progress_ms = ?1,
             last_watched_at = ?2,
             watched = CASE
                 WHEN watched = 1 THEN 1
                 WHEN (SELECT dur FROM d) > 0
                      AND ?1 * 100 >= (SELECT dur FROM d) * 75
                 THEN 1
                 ELSE 0
             END
         WHERE id = ?3",
        params![progress_ms, now, file_id],
    )
    .map_err(|e| format!("update progress: {e}"))?;
    Ok(())
}

/// Right-click "Mark as watched" — sets the watched bit and zeroes the
/// progress (so the next play prompts to start over, not resume).
#[tauri::command(async)]
pub fn library_mark_watched(
    db: State<'_, LibraryDb>,
    file_id: i64,
) -> Result<(), String> {
    crate::log!("library", "mark_watched file_id={file_id}");
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files
         SET watched = 1, watch_progress_ms = 0, last_watched_at = ?1
         WHERE id = ?2",
        params![now, file_id],
    )
    .map_err(|e| format!("mark watched: {e}"))?;
    Ok(())
}

/// Right-click "Reset progress" — clears watch_progress_ms AND the
/// watched flag (per directive: "if it's manually marked as having been
/// watched, or it was 'watched' per the 75% threshold, it resets").
#[tauri::command(async)]
pub fn library_reset_progress(
    db: State<'_, LibraryDb>,
    file_id: i64,
) -> Result<(), String> {
    crate::log!("library", "reset_progress file_id={file_id}");
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files
         SET watch_progress_ms = 0, watched = 0, last_watched_at = NULL
         WHERE id = ?1",
        params![file_id],
    )
    .map_err(|e| format!("reset progress: {e}"))?;
    Ok(())
}

// ── Reconciliation engine ───────────────────────────────────────────

#[derive(serde::Serialize, Clone)]
pub struct ProbablePair {
    pub left: LibraryRow,
    pub right: LibraryRow,
    pub signals: Vec<String>,
    pub is_likely_cut_difference: bool,
}

/// Detect identity pairs likely to be the same content. O(n^2) over the
/// identity set; for personal libraries (up to ~10k) this completes in a
/// few hundred ms. Filters out pairs the user has dismissed.
///
/// Returns at most one pair per (left, right) ordering — we sort by id so
/// the lower id is always "left" and dedupe accordingly.
#[tauri::command(async)]
pub fn library_find_probable_pairs(
    db: State<'_, LibraryDb>,
) -> Result<Vec<ProbablePair>, String> {
    find_probable_pairs_core(&db)
}

pub fn find_probable_pairs_core(
    db: &LibraryDb,
) -> Result<Vec<ProbablePair>, String> {
    let started = std::time::Instant::now();
    let rows = crate::library::index::list_files_with_identity(&db)?;
    // Pick one representative file per identity for the engine — true
    // duplicates within an identity aren't "probable pairs", they're
    // certain matches handled by the indexer.
    //
    // CRITICAL: skip is_missing files entirely. When a user deletes a
    // file via Explorer (or the file is offline), the row stays in the
    // DB but its path is gone — surfacing it as a reconcile candidate
    // both wastes the user's time AND triggers crashes if they try to
    // act on it. If an identity has *only* missing files, the whole
    // identity is excluded from comparison.
    let mut by_identity: HashMap<i64, (crate::library::model::LibraryFile, LibraryIdentity)> =
        HashMap::new();
    for (f, i) in rows {
        if f.is_missing {
            continue;
        }
        // Skip files that live inside an OS recycle bin (Synology
        // `#recycle`, Windows `$RECYCLE.BIN`, etc.). The indexer
        // started skipping these directories outright, but pre-existing
        // rows may still reference them — this filter catches those so
        // a deleted file doesn't keep surfacing as a probable-pair
        // candidate.
        if crate::library::index::path_is_in_recycle_bin(&f.path) {
            continue;
        }
        by_identity.entry(i.id).or_insert((f, i));
    }
    let mut entries: Vec<(crate::library::model::LibraryFile, LibraryIdentity)> =
        by_identity.into_values().collect();
    // Deterministic order (HashMap order used to decide which side of a
    // pair was "left", i.e. parsed from its filename).
    entries.sort_by_key(|(_, i)| i.id);

    // Pull dismissals so we can skip those pairs. Borrow handling needs
    // an outer Vec<(String, String)> so the prepared statement can drop
    // before the lock guard does (we then build the HashSet from the Vec).
    let dismissed: std::collections::HashSet<(String, String)> = {
        let conn = db.lock();
        let pairs: Vec<(String, String)> = match conn
            .prepare("SELECT fingerprint_a, fingerprint_b FROM library_dismissed_pairs")
        {
            Ok(mut stmt) => stmt
                .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
                .and_then(|it| it.collect::<Result<Vec<_>, _>>())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        pairs.into_iter().collect()
    };

    // Pull active snoozes (snooze_until > now). Same canonical-order
    // contract as dismissed pairs. Stale snoozes are ignored — we don't
    // bother garbage-collecting them, they just stop matching naturally.
    let snoozed: std::collections::HashSet<(String, String)> = {
        let now = now_unix();
        let conn = db.lock();
        let pairs: Vec<(String, String)> = match conn.prepare(
            "SELECT fingerprint_a, fingerprint_b FROM library_snoozed_pairs WHERE snooze_until > ?1",
        ) {
            Ok(mut stmt) => stmt
                .query_map(params![now], |r| {
                    Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                })
                .and_then(|it| it.collect::<Result<Vec<_>, _>>())
                .unwrap_or_default(),
            Err(_) => Vec::new(),
        };
        pairs.into_iter().collect()
    };

    // Temporal correlation window: per-folder set of folders that had a
    // file vanish in the last N days. When two candidate identities both
    // live in such a folder, the engine adds a "temporal correlation"
    // signal — known file vanished + this one appeared in its place.
    const TEMPORAL_WINDOW_DAYS: i64 = 14;
    let temporal_cutoff = now_unix() - TEMPORAL_WINDOW_DAYS * 86_400;
    let recent_vanished_folders: std::collections::HashSet<String> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare(
                "SELECT DISTINCT path FROM library_files
                 WHERE missing_since IS NOT NULL AND missing_since >= ?1",
            )
            .map_err(|e| format!("prepare vanished: {e}"))?;
        let paths: Vec<String> = stmt
            .query_map(params![temporal_cutoff], |r| r.get::<_, String>(0))
            .map_err(|e| format!("query vanished: {e}"))?
            .filter_map(|r| r.ok())
            .collect();
        paths
            .into_iter()
            .filter_map(|p| {
                std::path::Path::new(&p)
                    .parent()
                    .map(|d| d.to_string_lossy().to_string())
            })
            .collect()
    };

    crate::log!(
        "library",
        "find_probable_pairs: scoring {} identities vs each other ({} folder(s) with recent missings)",
        entries.len(),
        recent_vanished_folders.len()
    );
    let candidates = probable_pair_candidates(&entries);
    let mut out: Vec<ProbablePair> = Vec::new();
    'pairs: for (i, j) in candidates {
        {
            if out.len() >= PROBABLE_PAIR_CAP {
                crate::log!(
                    "library",
                    "find_probable_pairs: capped at {PROBABLE_PAIR_CAP} pair(s) — resolve some and re-run"
                );
                break 'pairs;
            }
            let (left_file, left_id) = &entries[i];
            let (right_file, right_id) = &entries[j];
            // Skip dismissed pairs (canonical order: lower fingerprint first).
            let (fa, fb) = if left_id.cheap_fingerprint < right_id.cheap_fingerprint {
                (&left_id.cheap_fingerprint, &right_id.cheap_fingerprint)
            } else {
                (&right_id.cheap_fingerprint, &left_id.cheap_fingerprint)
            };
            if dismissed.contains(&(fa.clone(), fb.clone())) {
                continue;
            }
            if snoozed.contains(&(fa.clone(), fb.clone())) {
                continue;
            }
            // Either file's folder has a recently-vanished sibling → fire
            // the temporal-correlation signal. Same-folder upgrade is the
            // canonical case but cross-folder still counts (user dragged
            // the upgrade into a different organized location).
            let temporal_correlation = {
                let left_dir = std::path::Path::new(&left_file.path)
                    .parent()
                    .map(|d| d.to_string_lossy().to_string())
                    .unwrap_or_default();
                let right_dir = std::path::Path::new(&right_file.path)
                    .parent()
                    .map(|d| d.to_string_lossy().to_string())
                    .unwrap_or_default();
                recent_vanished_folders.contains(&left_dir)
                    || recent_vanished_folders.contains(&right_dir)
            };
            let verdict = crate::library::reconcile::score_identity_pair(
                left_id,
                std::path::Path::new(&left_file.path),
                left_file.resolution.as_deref(),
                left_file.codec.as_deref(),
                right_id,
                Some(std::path::Path::new(&right_file.path)),
                right_file.resolution.as_deref(),
                right_file.codec.as_deref(),
                temporal_correlation,
            );
            if verdict.band == crate::library::reconcile::MatchBand::Probable {
                let cut_diff = crate::library::reconcile::is_likely_cut_difference(
                    left_id.duration_ms as u64,
                    right_id.duration_ms as u64,
                );
                let left_row = build_row(&db, left_file.id)?;
                let right_row = build_row(&db, right_file.id)?;
                if let (Some(l), Some(r)) = (left_row, right_row) {
                    out.push(ProbablePair {
                        left: l,
                        right: r,
                        signals: verdict.signals,
                        is_likely_cut_difference: cut_diff,
                    });
                }
            }
        }
    }
    crate::log!(
        "library",
        "find_probable_pairs: {} probable pair(s) found in {:?}",
        out.len(),
        started.elapsed()
    );
    Ok(out)
}

/// Max ProbablePairs returned per run (the review dialog can't use more).
const PROBABLE_PAIR_CAP: usize = 500;

/// Index pairs `(i, j)`, `i < j`, that CAN score Probable in
/// `score_identity_pair(entries[i] as new, entries[j] as existing)`.
/// Exact pre-filter (same results as scoring every pair): Probable needs
/// either equal TMDb ids, or `titles_match(filename title of i, stored
/// title of j)` — which requires at least one shared title token. So we
/// tokenize each side ONCE and only pair entries that share a token
/// (inverted index) or a TMDb id. Sorted for deterministic output.
fn probable_pair_candidates(
    entries: &[(crate::library::model::LibraryFile, LibraryIdentity)],
) -> Vec<(usize, usize)> {
    use crate::library::reconcile::title_tokens;
    let left_tokens: Vec<Vec<String>> = entries
        .iter()
        .map(|(f, _)| {
            title_tokens(&crate::library::metadata::parse_filename(std::path::Path::new(&f.path)).title)
        })
        .collect();
    let mut by_token: HashMap<String, Vec<usize>> = HashMap::new();
    let mut by_tmdb: HashMap<i64, Vec<usize>> = HashMap::new();
    for (j, (_, ident)) in entries.iter().enumerate() {
        let mut toks = title_tokens(ident.movie_title.as_deref().unwrap_or(""));
        toks.sort();
        toks.dedup();
        for t in toks {
            by_token.entry(t).or_default().push(j);
        }
        if let Some(t) = ident.tmdb_id {
            by_tmdb.entry(t).or_default().push(j);
        }
    }
    let mut set: std::collections::BTreeSet<(usize, usize)> = std::collections::BTreeSet::new();
    for (i, toks) in left_tokens.iter().enumerate() {
        for t in toks {
            if let Some(js) = by_token.get(t) {
                for &j in js {
                    if j > i {
                        set.insert((i, j));
                    }
                }
            }
        }
    }
    for js in by_tmdb.values() {
        for (a, &i) in js.iter().enumerate() {
            for &j in &js[a + 1..] {
                set.insert((i.min(j), i.max(j)));
            }
        }
    }
    set.into_iter().collect()
}

/// Helper: load a LibraryRow by file_id. Used by reconciliation pair
/// hydration so the dialog has full poster + metadata available.
fn build_row(db: &LibraryDb, file_id: i64) -> Result<Option<LibraryRow>, String> {
    let conn = db.lock();
    let result = conn.query_row(
        "SELECT
            f.id, f.path, f.watched_folder_id, f.identity_id,
            f.size_bytes, f.modified_unix, f.resolution, f.codec,
            f.is_missing, f.watch_progress_ms, f.last_watched_at,
            f.watched, f.added_at, f.drift_warning,
            i.id, i.cheap_fingerprint, i.strong_fingerprint, i.duration_ms,
            i.tmdb_id, i.movie_title, i.movie_year, i.movie_director,
            i.movie_plot, i.movie_stars_json, i.genres_json,
            i.mpaa_rating, i.imdb_id, i.imdb_rating,
            i.poster_url, i.poster_local_path,
            i.custom_thumbnail_path, i.notes, i.family_rating,
            i.non_family_friendly, i.priority_for_profile,
            i.no_profile_necessary,
            i.manual_title, i.manual_year, i.manual_thumbnail,
            i.manual_director, i.manual_plot,
            i.first_seen_at, i.last_updated_at,
            f.has_free_sibling,
            i.maps_filtered_tier, i.maps_filtered_summary,
            i.maps_unfiltered_tier, i.maps_unfiltered_summary,
            f.has_subtitle,
            i.is_3d,
            i.is_extended,
            i.is_documentary,
            f.profile_complete,
            i.is_background
         FROM library_files f
         JOIN library_identities i ON i.id = f.identity_id
         WHERE f.id = ?1",
        params![file_id],
        |r| Ok(row_from(r)),
    );
    match result {
        Ok((file, identity)) => {
            let tags = load_tags_for(&conn, identity.id)?;
            let collections = load_collections_for(&conn, identity.id)?;
            let series = load_series_for(&conn, identity.id)?;
            let profile_status = profile_status_from_row(&file, identity.no_profile_necessary);
            Ok(Some(LibraryRow { file, identity, tags, profile_status, collections, series }))
        }
        Err(rusqlite::Error::QueryReturnedNoRows) => Ok(None),
        Err(e) => Err(format!("query row: {e}")),
    }
}

#[derive(serde::Deserialize)]
pub struct TransferChecklist {
    pub tags: bool,
    pub notes: bool,
    pub family_rating: bool,
    pub custom_thumbnail: bool,
    pub non_family_friendly: bool,
    pub priority_for_profile: bool,
    pub no_profile_necessary: bool,
    pub collections: bool,
    pub series_membership: bool,
    pub profile_link: bool,
    pub watch_history: bool,
}

/// Apply curation from `from_identity` onto `to_identity`. Watch history
/// = MERGE (union), per directive. All other fields = COPY when the
/// target's field is empty and `from`'s is non-empty (manual overrides on
/// the target win). Drift_warning is set on every file pointing to the
/// target identity so the user is forced to re-verify any .free.
#[tauri::command(async)]
pub fn library_transfer_curation(
    db: State<'_, LibraryDb>,
    from_identity: i64,
    to_identity: i64,
    checklist: TransferChecklist,
) -> Result<(), String> {
    transfer_curation_core(&db, from_identity, to_identity, checklist)
}

pub fn transfer_curation_core(
    db: &LibraryDb,
    from_identity: i64,
    to_identity: i64,
    checklist: TransferChecklist,
) -> Result<(), String> {
    if from_identity == to_identity {
        return Err("Source and target are the same identity.".into());
    }
    let now = now_unix();
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;

    if checklist.tags {
        // Copy tags from source onto target (deduplicated by PK collision).
        tx.execute(
            "INSERT OR IGNORE INTO library_tags(identity_id, tag)
             SELECT ?1, tag FROM library_tags WHERE identity_id = ?2",
            params![to_identity, from_identity],
        )
        .map_err(|e| format!("copy tags: {e}"))?;
    }
    if checklist.notes
        || checklist.family_rating
        || checklist.custom_thumbnail
        || checklist.non_family_friendly
        || checklist.priority_for_profile
        || checklist.no_profile_necessary
    {
        // Per-field copy — only when source has a value AND target is empty.
        if checklist.notes {
            tx.execute(
                "UPDATE library_identities SET notes = COALESCE(notes,
                    (SELECT notes FROM library_identities WHERE id = ?2))
                 WHERE id = ?1",
                params![to_identity, from_identity],
            ).map_err(|e| format!("copy notes: {e}"))?;
        }
        if checklist.family_rating {
            tx.execute(
                "UPDATE library_identities SET family_rating = COALESCE(family_rating,
                    (SELECT family_rating FROM library_identities WHERE id = ?2))
                 WHERE id = ?1",
                params![to_identity, from_identity],
            ).map_err(|e| format!("copy family rating: {e}"))?;
        }
        if checklist.custom_thumbnail {
            tx.execute(
                "UPDATE library_identities SET custom_thumbnail_path = COALESCE(custom_thumbnail_path,
                    (SELECT custom_thumbnail_path FROM library_identities WHERE id = ?2))
                 WHERE id = ?1",
                params![to_identity, from_identity],
            ).map_err(|e| format!("copy thumbnail: {e}"))?;
        }
        if checklist.non_family_friendly {
            tx.execute(
                "UPDATE library_identities SET non_family_friendly = MAX(non_family_friendly,
                    (SELECT non_family_friendly FROM library_identities WHERE id = ?2))
                 WHERE id = ?1",
                params![to_identity, from_identity],
            ).map_err(|e| format!("copy nff: {e}"))?;
        }
        if checklist.priority_for_profile {
            tx.execute(
                "UPDATE library_identities SET priority_for_profile = MAX(priority_for_profile,
                    (SELECT priority_for_profile FROM library_identities WHERE id = ?2))
                 WHERE id = ?1",
                params![to_identity, from_identity],
            ).map_err(|e| format!("copy priority: {e}"))?;
        }
        if checklist.no_profile_necessary {
            tx.execute(
                "UPDATE library_identities SET no_profile_necessary = MAX(no_profile_necessary,
                    (SELECT no_profile_necessary FROM library_identities WHERE id = ?2))
                 WHERE id = ?1",
                params![to_identity, from_identity],
            ).map_err(|e| format!("copy no-profile-needed: {e}"))?;
        }
        tx.execute(
            "UPDATE library_identities SET last_updated_at = ?1 WHERE id = ?2",
            params![now, to_identity],
        )
        .map_err(|e| format!("bump last_updated_at: {e}"))?;
    }
    if checklist.collections {
        tx.execute(
            "INSERT OR IGNORE INTO library_collection_items(collection_id, identity_id, position)
             SELECT collection_id, ?1, position FROM library_collection_items
             WHERE identity_id = ?2",
            params![to_identity, from_identity],
        )
        .map_err(|e| format!("copy collections: {e}"))?;
    }
    if checklist.series_membership {
        tx.execute(
            "INSERT OR IGNORE INTO library_series_items(series_id, identity_id, season, position)
             SELECT series_id, ?1, season, position FROM library_series_items
             WHERE identity_id = ?2",
            params![to_identity, from_identity],
        )
        .map_err(|e| format!("copy series: {e}"))?;
    }
    if checklist.watch_history {
        // Move watch_log entries from files belonging to FROM identity
        // onto an arbitrary file of the TO identity. The log isn't shown
        // grouped today; preserving the union is the point.
        let to_file_id: Option<i64> = tx
            .query_row(
                "SELECT id FROM library_files WHERE identity_id = ?1 LIMIT 1",
                params![to_identity],
                |r| r.get(0),
            )
            .ok();
        if let Some(target_file_id) = to_file_id {
            tx.execute(
                "INSERT INTO library_watch_log(file_id, started_at, ended_at, end_progress_ms)
                 SELECT ?1, started_at, ended_at, end_progress_ms
                 FROM library_watch_log
                 WHERE file_id IN (SELECT id FROM library_files WHERE identity_id = ?2)",
                params![target_file_id, from_identity],
            )
            .map_err(|e| format!("merge watch log: {e}"))?;
        }
    }
    if checklist.profile_link {
        // Profile link is computed from .free siblings on disk (no DB
        // field). Setting drift_warning forces user re-verification per
        // directive: "Profile is copied but always lands in needs
        // re-verify state, never verified, regardless of prior state."
        tx.execute(
            "UPDATE library_files SET drift_warning = 1
             WHERE identity_id = ?1",
            params![to_identity],
        )
        .map_err(|e| format!("mark drift: {e}"))?;
    }

    tx.commit().map_err(|e| format!("commit transfer: {e}"))?;
    Ok(())
}

/// Action log channel for the frontend. Every notable user action
/// (click, drag, scope change, etc.) calls this with a short string
/// so the terminal-attached console shows causal traces alongside
/// backend events.
#[tauri::command(async)]
pub fn library_dbg(msg: String) -> Result<(), String> {
    crate::log!("ui", "{msg}");
    Ok(())
}

/// Stop flagging a (left, right) pair as a probable match — user said
/// "not the same movie" (or explicitly chose Keep Both). Lower fingerprint
/// goes first so order-flipped re-evaluations still match.
#[tauri::command(async)]
pub fn library_dismiss_pair(
    db: State<'_, LibraryDb>,
    fingerprint_a: String,
    fingerprint_b: String,
) -> Result<(), String> {
    let (fa, fb) = if fingerprint_a < fingerprint_b {
        (fingerprint_a, fingerprint_b)
    } else {
        (fingerprint_b, fingerprint_a)
    };
    crate::log!(
        "library",
        "dismiss_pair fp_a={}… fp_b={}…",
        &fa[..fa.len().min(8)],
        &fb[..fb.len().min(8)]
    );
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT OR REPLACE INTO library_dismissed_pairs(fingerprint_a, fingerprint_b, dismissed_at)
         VALUES (?1, ?2, ?3)",
        params![fa, fb, now],
    )
    .map_err(|e| format!("dismiss pair: {e}"))?;
    Ok(())
}

/// Snooze a probable pair for `hours` (default 24). Different from
/// `library_dismiss_pair` — that's permanent ("not the same movie"),
/// this is "I'll decide later, ask me in a day." find_probable_pairs
/// filters pairs whose snooze_until is in the future.
#[tauri::command(async)]
pub fn library_snooze_pair(
    db: State<'_, LibraryDb>,
    fingerprint_a: String,
    fingerprint_b: String,
    hours: Option<i64>,
) -> Result<(), String> {
    let (fa, fb) = if fingerprint_a < fingerprint_b {
        (fingerprint_a, fingerprint_b)
    } else {
        (fingerprint_b, fingerprint_a)
    };
    let h = hours.unwrap_or(24);
    crate::log!(
        "library",
        "snooze_pair fp_a={}… fp_b={}… hours={h}",
        &fa[..fa.len().min(8)],
        &fb[..fb.len().min(8)]
    );
    let snooze_until = now_unix() + h * 3600;
    let conn = db.lock();
    conn.execute(
        "INSERT OR REPLACE INTO library_snoozed_pairs(fingerprint_a, fingerprint_b, snooze_until)
         VALUES (?1, ?2, ?3)",
        params![fa, fb, snooze_until],
    )
    .map_err(|e| format!("snooze pair: {e}"))?;
    Ok(())
}

#[derive(serde::Serialize)]
pub struct DuplicateCluster {
    pub identity_id: i64,
    pub files: Vec<LibraryRow>,
}

/// Find clusters of TRUE-duplicate files (same identity → multiple file
/// paths). Single result row per cluster, with all member files joined
/// in. The directive's "Quality variant / Different cut" cluster types
/// fall out of `library_find_probable_pairs` (PROBABLE matches); this
/// command handles the simpler "same fingerprint" case.
#[tauri::command(async)]
pub fn library_find_duplicates(
    db: State<'_, LibraryDb>,
) -> Result<Vec<DuplicateCluster>, String> {
    find_duplicates_core(&db)
}

pub fn find_duplicates_core(
    db: &LibraryDb,
) -> Result<Vec<DuplicateCluster>, String> {
    let rows = crate::library::index::list_files_with_identity(&db)?;
    let mut grouped: HashMap<i64, Vec<crate::library::model::LibraryFile>> = HashMap::new();
    for (f, _) in &rows {
        // Skip files the indexer has flagged as missing on disk —
        // they're not real duplicates of anything anymore, just stale
        // DB rows waiting to be cleaned up. Including them produced
        // ghost clusters (e.g. "this missing file pairs with this real
        // file") that the user couldn't actually resolve.
        if f.is_missing {
            continue;
        }
        grouped.entry(f.identity_id).or_default().push(f.clone());
    }
    let mut out: Vec<DuplicateCluster> = Vec::new();
    for (identity_id, files) in grouped {
        if files.len() < 2 {
            continue;
        }
        let mut hydrated = Vec::new();
        for f in files {
            if let Some(row) = build_row(&db, f.id)? {
                hydrated.push(row);
            }
        }
        if hydrated.len() >= 2 {
            out.push(DuplicateCluster { identity_id, files: hydrated });
        }
    }
    Ok(out)
}

/// Comparison key for the fuzzy-duplicate matcher: strips variant
/// markers ("3D", "Extended", "Director's Cut", trailing year, etc.),
/// punctuation, and case so "Mary Poppins (1964)" and "Mary Poppins
/// 1964" hash to the same key.
///
/// No regex dep — does it with simple string scans + the existing
/// variant constants. Bit verbose but keeps Cargo.toml lean.
fn fuzzy_title_key(title: &str) -> String {
    // Lowercase + replace any non-alphanumeric with whitespace so
    // "Mary-Poppins.1964" tokenizes to ["mary", "poppins", "1964"].
    let lowered: String = title
        .to_lowercase()
        .chars()
        .map(|c| if c.is_alphanumeric() { c } else { ' ' })
        .collect();
    // Drop year-like trailing tokens (4 digits 1900-2099) and known
    // variant words. Tokenize, filter, rejoin.
    const VARIANT_TOKENS: &[&str] = &[
        "3d",
        "extended",
        "edition",
        "director",
        "directors",
        "cut",
        "final",
        "theatrical",
        "unrated",
        "uncut",
        "special",
    ];
    lowered
        .split_whitespace()
        .filter(|tok| {
            // Drop years.
            if tok.len() == 4 && tok.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(y) = tok.parse::<u32>() {
                    if (1900..=2099).contains(&y) {
                        return false;
                    }
                }
            }
            !VARIANT_TOKENS.contains(tok)
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Levenshtein-distance based similarity score in [0, 1]. Used by
/// the fuzzy duplicate detector. 1.0 = identical strings; 0.0 = no
/// shared characters at the same positions.
fn similarity(a: &str, b: &str) -> f64 {
    if a == b {
        return 1.0;
    }
    let alen = a.chars().count();
    let blen = b.chars().count();
    if alen == 0 || blen == 0 {
        return 0.0;
    }
    // Simple DP Levenshtein. Capped at 60 chars per side for perf —
    // movie titles never approach that.
    let a_chars: Vec<char> = a.chars().take(60).collect();
    let b_chars: Vec<char> = b.chars().take(60).collect();
    let m = a_chars.len();
    let n = b_chars.len();
    let mut prev = (0..=n).collect::<Vec<_>>();
    let mut curr = vec![0usize; n + 1];
    for i in 1..=m {
        curr[0] = i;
        for j in 1..=n {
            let cost = if a_chars[i - 1] == b_chars[j - 1] { 0 } else { 1 };
            curr[j] = (prev[j] + 1)
                .min(curr[j - 1] + 1)
                .min(prev[j - 1] + cost);
        }
        std::mem::swap(&mut prev, &mut curr);
    }
    let dist = prev[n] as f64;
    let max_len = m.max(n) as f64;
    1.0 - dist / max_len
}

/// One side of a fuzzy-duplicate candidate pair. Includes the full
/// library row so the modal can render rich detail without a second
/// round-trip.
#[derive(serde::Serialize)]
pub struct FuzzyDupCandidate {
    pub row: LibraryRow,
}

#[derive(serde::Serialize)]
pub struct FuzzyDupPair {
    pub a: FuzzyDupCandidate,
    pub b: FuzzyDupCandidate,
    /// 0..=100 (rounded similarity*100). Used to sort high-confidence
    /// pairs to the top of the review modal.
    pub score: u32,
}

/// "Find possible duplicates" tool. Compares every pair of identities
/// by fuzzy-matched title + year. Pair is emitted when:
///   - title similarity ≥ 0.85 after stripping variant markers
///   - year within ±1 (or both null)
///   - same is_3d flag (3D releases are not duplicates of their 2D
///     counterparts — different content)
///   - same is_extended flag (Extended cut is a different release)
///   - skips rows flagged is_missing (no point reviewing what's gone)
///   - skips exact-duplicate identities (those are caught by
///     library_find_duplicates already)
///
/// Bounded at 5000 candidate pairs to keep the review modal sane on
/// large libraries; the user can re-run after resolving the first set.
#[tauri::command(async)]
pub fn library_find_possible_duplicates(
    db: State<'_, LibraryDb>,
) -> Result<Vec<FuzzyDupPair>, String> {
    let rows = crate::library::index::list_files_with_identity(&db)?;
    // De-dupe by identity_id (we want one row per identity, picking
    // the largest file as the canonical representative).
    let mut by_identity: HashMap<i64, (crate::library::model::LibraryFile, crate::library::model::LibraryIdentity)> = HashMap::new();
    for (f, i) in rows {
        if f.is_missing {
            continue;
        }
        match by_identity.get(&i.id) {
            Some((existing_f, _)) if existing_f.size_bytes >= f.size_bytes => {}
            _ => {
                by_identity.insert(i.id, (f, i));
            }
        }
    }
    // Pre-compute fuzzy keys so we don't pay the regex cost per
    // O(N²) iteration.
    let candidates: Vec<(i64, String, Option<i64>, bool, bool)> = by_identity
        .iter()
        .map(|(id, (_, i))| {
            let title = i.movie_title.as_deref().unwrap_or("");
            (*id, fuzzy_title_key(title), i.movie_year, i.is_3d, i.is_extended)
        })
        .collect();
    let index_pairs = fuzzy_dup_pairs(&candidates);
    const HARD_PAIR_CAP: usize = 5000;
    let mut pairs: Vec<FuzzyDupPair> = Vec::new();
    'outer: for (i, j, score) in index_pairs {
        {
            let a = &candidates[i];
            let b = &candidates[j];
            let Some(row_a) = build_row(&db, by_identity[&a.0].0.id)? else { continue };
            let Some(row_b) = build_row(&db, by_identity[&b.0].0.id)? else { continue };
            pairs.push(FuzzyDupPair {
                a: FuzzyDupCandidate { row: row_a },
                b: FuzzyDupCandidate { row: row_b },
                score: (score * 100.0).round() as u32,
            });
            if pairs.len() >= HARD_PAIR_CAP {
                break 'outer;
            }
        }
    }
    pairs.sort_by(|x, y| y.score.cmp(&x.score));
    Ok(pairs)
}

const FUZZY_SCORE_THRESHOLD: f64 = 0.85;

/// Candidate pairs `(i, j, similarity)` for the fuzzy duplicate finder:
/// non-empty keys, same 3D / extended flags, years within ±1 (or either
/// unknown), similarity ≥ 0.85. Same result set as comparing every pair,
/// but sorted by key length so each entry is only compared with keys
/// whose length makes 0.85 reachable (Levenshtein distance ≥ length
/// difference), which turns the O(N²) Levenshtein sweep into a narrow
/// band. Pairs come back ordered by (identity id, identity id).
fn fuzzy_dup_pairs(candidates: &[(i64, String, Option<i64>, bool, bool)]) -> Vec<(usize, usize, f64)> {
    // (capped char length as `similarity` sees it, index)
    let mut order: Vec<(usize, usize)> = candidates
        .iter()
        .enumerate()
        .filter(|(_, c)| !c.1.is_empty())
        .map(|(k, c)| (c.1.chars().take(60).count(), k))
        .collect();
    order.sort_by_key(|&(len, k)| (len, candidates[k].0));
    let mut out: Vec<(usize, usize, f64)> = Vec::new();
    for x in 0..order.len() {
        let (m, ia) = order[x];
        for &(n, ib) in &order[x + 1..] {
            // n ≥ m. Upper bound on similarity: 1 - (n - m) / n — it only
            // falls as n grows, so stop at the first miss.
            if n > 0 && 1.0 - ((n - m) as f64 / n as f64) < FUZZY_SCORE_THRESHOLD {
                break;
            }
            let a = &candidates[ia];
            let b = &candidates[ib];
            if a.3 != b.3 || a.4 != b.4 {
                continue;
            }
            if let (Some(ya), Some(yb)) = (a.2, b.2) {
                if (ya - yb).abs() > 1 {
                    continue;
                }
            }
            let score = similarity(&a.1, &b.1);
            if score < FUZZY_SCORE_THRESHOLD {
                continue;
            }
            // Keep the lower identity id on the left.
            let (l, r) = if a.0 <= b.0 { (ia, ib) } else { (ib, ia) };
            out.push((l, r, score));
        }
    }
    out.sort_by_key(|&(l, r, _)| (candidates[l].0, candidates[r].0));
    out
}

/// Validate a user-supplied new file name for `rename_file` (local
/// command and the LAN Host's `rename_file` both call this). Returns the
/// trimmed name. Rejects anything that could leave the file's directory
/// or that Windows can't store: path separators, `..`, drive colons,
/// `<>:"|?*`, control chars, trailing dot, empty names.
pub fn validate_new_basename(raw: &str) -> Result<&str, String> {
    let name = raw.trim();
    if name.is_empty() {
        return Err("New name can't be empty.".into());
    }
    if name.contains('\\') || name.contains('/') {
        return Err("New name can't contain path separators.".into());
    }
    if name == "." || name.contains("..") {
        return Err("New name can't contain \"..\".".into());
    }
    if let Some(c) = name
        .chars()
        .find(|c| c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '|' | '?' | '*'))
    {
        return Err(format!("New name can't contain {c:?}."));
    }
    if name.ends_with('.') || name.ends_with(' ') {
        return Err("New name can't end with a dot or space.".into());
    }
    if is_windows_reserved_name(name) {
        return Err(format!("\"{name}\" is a reserved Windows device name."));
    }
    Ok(name)
}

/// CON, PRN, AUX, NUL, COM1-9, LPT1-9 — reserved by Windows with or
/// without an extension (`nul.mp4` is still the NUL device).
fn is_windows_reserved_name(name: &str) -> bool {
    let stem = name.split('.').next().unwrap_or(name).trim_end().to_ascii_uppercase();
    match stem.as_str() {
        "CON" | "PRN" | "AUX" | "NUL" => true,
        s if s.len() == 4 && (s.starts_with("COM") || s.starts_with("LPT")) => {
            matches!(s.as_bytes()[3], b'1'..=b'9')
        }
        _ => false,
    }
}

/// Rename a library file on disk (same directory) and update its row.
/// `new_basename` is the WHOLE new file name, extension included. Shared
/// by the local `library_rename_file` command and the LAN Host's
/// `rename_file` so both behave identically: same validation, same
/// "target already exists" refusal. Returns the new path.
pub fn rename_file_core(
    db: &LibraryDb,
    file_id: i64,
    new_basename: &str,
) -> Result<String, String> {
    let trimmed = validate_new_basename(new_basename)?;
    let conn = db.lock();
    let old_path: String = conn
        .query_row(
            "SELECT path FROM library_files WHERE id = ?1",
            params![file_id],
            |r| r.get(0),
        )
        .map_err(|e| format!("file row missing: {e}"))?;
    drop(conn);
    let old_pb = std::path::Path::new(&old_path);
    let parent = old_pb
        .parent()
        .ok_or_else(|| "file has no parent dir".to_string())?;
    let new_path = parent.join(trimmed);
    let new_path_str = new_path
        .to_str()
        .ok_or_else(|| "new path not utf-8".to_string())?
        .to_string();
    if new_path.exists() {
        return Err(format!(
            "A file with that name already exists at {new_path_str}"
        ));
    }
    std::fs::rename(old_pb, &new_path)
        .map_err(|e| format!("rename {old_path} → {new_path_str}: {e}"))?;
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files SET path = ?1 WHERE id = ?2",
        params![new_path_str, file_id],
    )
    .map_err(|e| format!("update path: {e}"))?;
    crate::log!("library", "rename_file: {old_path} → {new_path_str}");
    Ok(new_path_str)
}

#[cfg(test)]
mod validate_new_basename_tests {
    use super::validate_new_basename;

    #[test]
    fn rejects_reserved_device_names() {
        for n in [
            "CON", "con", "PRN", "aux", "NUL", "nul.mp4", "COM1", "com9.mkv",
            "LPT1", "lpt5.txt", "Con.tar.gz",
        ] {
            assert!(validate_new_basename(n).is_err(), "should reject {n}");
        }
    }

    #[test]
    fn accepts_similar_ordinary_names() {
        for n in [
            "Console.mp4", "CONTACT.mkv", "COM0.mp4", "COM10.mp4", "LPT.mp4",
            "Aux Movie.mp4", "nullify.mp4", "Movie (2020).mkv",
        ] {
            assert!(validate_new_basename(n).is_ok(), "should accept {n}");
        }
    }
}

/// Rename a file ON DISK and update the library row. Used by the
/// fuzzy-duplicate review modal's inline-rename action: the user spots
/// a mis-named copy, types a clean name, hits OK — we rename the file
/// in place (same directory, new basename) and update the DB.
#[tauri::command(async)]
pub fn library_rename_file(
    db: State<'_, LibraryDb>,
    file_id: i64,
    new_basename: String,
) -> Result<String, String> {
    rename_file_core(&db, file_id, &new_basename)
}

/// One image result from a Google Custom Search image query.
#[derive(serde::Serialize, Clone)]
pub struct GoogleImage {
    /// Full-resolution image URL — what we download when the user picks
    /// it as a custom thumbnail.
    pub url: String,
    /// Thumbnail (small) URL for the picker grid. Google returns these
    /// pre-resized so we don't have to fetch every full-res image just
    /// to render the chooser.
    pub thumb_url: String,
    pub width: u32,
    pub height: u32,
    pub mime: String,
    pub source_page: String,
}

/// Google Custom Search JSON API — image search. Caller passes a
/// free-form query (typically "<title> <year> movie poster"). API key
/// + Search Engine ID come from the user's Settings; both must be set
/// or we return an error the UI surfaces as "configure in Settings".
///
/// Free quota: 100 queries / day per Google Cloud project. The user
/// will hit this on a heavy cleanup pass — we expose the upstream
/// error verbatim so they know it's a quota issue rather than ours.
#[tauri::command]
pub async fn library_google_image_search(
    query: String,
    api_key: String,
    cx: String,
) -> Result<Vec<GoogleImage>, String> {
    if api_key.trim().is_empty() || cx.trim().is_empty() {
        return Err("Google API key + Search Engine ID not configured.".into());
    }
    let trimmed_q = query.trim();
    if trimmed_q.is_empty() {
        return Err("Empty search query.".into());
    }
    let q_encoded = url_encode(trimmed_q);
    let url = format!(
        "https://customsearch.googleapis.com/customsearch/v1?key={key}&cx={cx}&q={q}&searchType=image&num=10&safe=off",
        key = url_encode(&api_key),
        cx = url_encode(&cx),
        q = q_encoded,
    );
    crate::log!("library:google", "image search: {trimmed_q}");
    let resp = tauri::async_runtime::spawn_blocking(move || {
        ureq::get(&url)
            .timeout(std::time::Duration::from_secs(15))
            .call()
    })
    .await
    .map_err(|e| format!("join error: {e}"))?;
    let body = match resp {
        Ok(r) => r.into_string().map_err(|e| format!("read body: {e}"))?,
        Err(ureq::Error::Status(code, response)) => {
            let body = response.into_string().unwrap_or_default();
            return Err(format!("Google CSE HTTP {code}: {body}"));
        }
        Err(e) => return Err(format!("HTTP error: {e}")),
    };
    let parsed: serde_json::Value =
        serde_json::from_str(&body).map_err(|e| format!("parse: {e} (body: {body})"))?;
    let items = parsed
        .get("items")
        .and_then(|v| v.as_array())
        .cloned()
        .unwrap_or_default();
    let out: Vec<GoogleImage> = items
        .into_iter()
        .filter_map(|it| {
            let url = it.get("link")?.as_str()?.to_string();
            let image = it.get("image")?;
            let thumb_url = image.get("thumbnailLink")?.as_str()?.to_string();
            let width = image.get("width")?.as_u64().unwrap_or(0) as u32;
            let height = image.get("height")?.as_u64().unwrap_or(0) as u32;
            let mime = it
                .get("mime")
                .and_then(|m| m.as_str())
                .unwrap_or("image/jpeg")
                .to_string();
            let source_page = it
                .get("image")
                .and_then(|i| i.get("contextLink"))
                .and_then(|c| c.as_str())
                .unwrap_or("")
                .to_string();
            Some(GoogleImage {
                url,
                thumb_url,
                width,
                height,
                mime,
                source_page,
            })
        })
        .collect();
    crate::log!("library:google", "image search → {} result(s)", out.len());
    Ok(out)
}

/// Minimal URL encoder — only handles characters Google CSE actually
/// cares about. Avoids pulling in a full urlencoding crate for two
/// callers' worth of usage.
fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                out.push(b as char);
            }
            _ => out.push_str(&format!("%{b:02X}")),
        }
    }
    out
}

/// Download an arbitrary image URL, save it into the poster-cache
/// directory, and set it as the identity's custom_thumbnail_path so
/// it takes precedence over the TMDb poster. Returns the cached path.
/// Used by the Google CSE "Find alt poster" picker — same plumbing as
/// the existing custom-thumbnail upload, just sourced from the web.
#[tauri::command]
pub async fn library_apply_image_url(
    db: State<'_, LibraryDb>,
    app: AppHandle,
    identity_id: i64,
    image_url: String,
) -> Result<String, String> {
    if !image_url.starts_with("https://") && !image_url.starts_with("http://") {
        return Err("URL must be http(s).".into());
    }
    let url_clone = image_url.clone();
    let body: Vec<u8> = tauri::async_runtime::spawn_blocking(move || {
        use std::io::Read;
        let resp = ureq::get(&url_clone)
            .timeout(std::time::Duration::from_secs(30))
            .call()
            .map_err(|e| format!("download {url_clone}: {e}"))?;
        let mut bytes: Vec<u8> = Vec::new();
        resp.into_reader()
            .take(20 * 1024 * 1024)
            .read_to_end(&mut bytes)
            .map_err(|e| format!("read body: {e}"))?;
        Ok::<Vec<u8>, String>(bytes)
    })
    .await
    .map_err(|e| format!("join: {e}"))??;
    if body.is_empty() {
        return Err("downloaded zero bytes".into());
    }
    // Save into the existing poster-cache directory with a content-hash
    // filename so re-downloading the same image is idempotent.
    let cache_dir = app
        .path()
        .app_local_data_dir()
        .map_err(|e| format!("app data dir: {e}"))?
        .join("poster-cache");
    std::fs::create_dir_all(&cache_dir)
        .map_err(|e| format!("create cache dir: {e}"))?;
    let hash = blake3::hash(&body);
    // Sniff extension from MIME-by-magic. Default jpg.
    let ext = if body.starts_with(b"\x89PNG") {
        "png"
    } else if body.starts_with(b"GIF8") {
        "gif"
    } else if body.len() > 12 && &body[0..4] == b"RIFF" && &body[8..12] == b"WEBP" {
        "webp"
    } else {
        "jpg"
    };
    let filename = format!("google_{}.{ext}", hash.to_hex());
    let dest = cache_dir.join(&filename);
    std::fs::write(&dest, &body).map_err(|e| format!("write: {e}"))?;
    let dest_str = dest
        .to_str()
        .ok_or_else(|| "cache path not utf-8".to_string())?
        .to_string();
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "UPDATE library_identities
            SET custom_thumbnail_path = ?1, manual_thumbnail = 1, last_updated_at = ?2
            WHERE id = ?3",
        params![dest_str, now, identity_id],
    )
    .map_err(|e| format!("update thumbnail: {e}"))?;
    crate::log!(
        "library",
        "apply_image_url: identity {identity_id} ← {filename} ({} bytes)",
        body.len()
    );
    Ok(dest_str)
}

/// Flip the non_family_friendly flag on a collection or series.
/// Family Mode reads this column to suppress whole groups.
#[tauri::command(async)]
pub fn library_set_scope_nff(
    db: State<'_, LibraryDb>,
    kind: String,
    id: i64,
    non_family_friendly: bool,
) -> Result<(), String> {
    let table = match kind.as_str() {
        "collection" => "library_collections",
        "series" => "library_series",
        _ => return Err(format!("unknown scope kind: {kind}")),
    };
    let conn = db.lock();
    conn.execute(
        &format!("UPDATE {table} SET non_family_friendly = ?1 WHERE id = ?2"),
        params![non_family_friendly as i64, id],
    )
    .map_err(|e| format!("set scope nff: {e}"))?;
    Ok(())
}

/// Probe one file via libmpv to read its actual resolution +
/// container-reported duration. Used by the Full Metadata Refresh
/// backfill: many old library rows have NULL resolution (the filename
/// didn't contain "1080p" etc.) and 0 duration (fingerprint never ran
/// or was interrupted). Touch each file once and fill in what's
/// missing — never overwrites an existing value, so user-curated rows
/// stay sticky.
///
/// Per-file: ~1-3s over SMB. Caller throttles by serial invocation.
#[tauri::command]
pub async fn library_probe_file(
    db: State<'_, LibraryDb>,
    file_id: i64,
) -> Result<bool, String> {
    let (path, identity_id, current_res, current_dur): (String, i64, Option<String>, i64) = {
        let conn = db.lock();
        conn.query_row(
            "SELECT f.path, f.identity_id, f.resolution, i.duration_ms
             FROM library_files f JOIN library_identities i ON i.id = f.identity_id
             WHERE f.id = ?1",
            params![file_id],
            |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?, r.get(3)?)),
        )
        .map_err(|e| format!("probe lookup: {e}"))?
    };
    // Treat marketing-label resolutions ("720p", "1080p", "4K") as
    // "needs probe" so the user gets raw WxH on the next Full
    // Metadata Refresh. They're still displayed if probing fails.
    let res_str = current_res.as_deref().unwrap_or("");
    let need_res = res_str.is_empty() || !res_str.contains('x');
    let need_dur = current_dur <= 0;
    if !need_res && !need_dur {
        return Ok(false); // nothing to do — already populated
    }
    if !std::path::Path::new(&path).exists() {
        return Ok(false);
    }
    // Transient libmpv handle. Same pattern fingerprint::compute uses
    // — vo=null, ao=null, paused — so we can read width/height/duration
    // without paying for decode setup.
    let path_clone = path.clone();
    let result: Result<(Option<String>, u64), String> = tauri::async_runtime::spawn_blocking(move || {
        use libmpv2::Mpv;
        let mpv = Mpv::with_initializer(|init| {
            init.set_option("vo", "null")?;
            init.set_option("ao", "null")?;
            init.set_option("pause", true)?;
            Ok(())
        })
        .map_err(|e| format!("libmpv init: {e:?}"))?;
        let _ = mpv.set_property("msg-level", "all=fatal");
        let handle = mpv.ctx.as_ptr();
        // Reuse the cmd_array helper from playback module's pattern.
        let cstrs = ["loadfile", path_clone.as_str()]
            .iter()
            .map(|s| std::ffi::CString::new(*s))
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| format!("CString: {e}"))?;
        let mut ptrs: Vec<*const std::os::raw::c_char> =
            cstrs.iter().map(|s| s.as_ptr()).collect();
        ptrs.push(std::ptr::null());
        let code = unsafe { libmpv2_sys::mpv_command(handle, ptrs.as_ptr() as *mut _) };
        if code != 0 {
            return Err(format!("loadfile {path_clone}: code={code}"));
        }
        // Poll for properties to populate. Resolution + duration usually
        // land within ~500ms even over SMB. Cap at 8s to handle slow
        // hosts; bail early once both are set.
        let deadline = std::time::Instant::now() + std::time::Duration::from_secs(8);
        let mut w: i64 = 0;
        let mut h: i64 = 0;
        let mut dur: f64 = 0.0;
        while std::time::Instant::now() < deadline {
            if w == 0 {
                w = mpv.get_property::<i64>("dwidth").unwrap_or(0);
            }
            if h == 0 {
                h = mpv.get_property::<i64>("dheight").unwrap_or(0);
            }
            if dur <= 0.0 {
                dur = mpv.get_property::<f64>("duration").unwrap_or(0.0);
            }
            if w > 0 && h > 0 && dur > 0.0 {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(120));
        }
        // Store raw "WxH" so the details panel can compute + display
        // the actual aspect ratio. Filename-parsed labels like "720p"
        // get backfilled to real dimensions on the next probe pass.
        let res = if w > 0 && h > 0 {
            Some(format!("{w}x{h}"))
        } else {
            None
        };
        let duration_ms = (dur * 1000.0) as u64;
        Ok((res, duration_ms))
    })
    .await
    .map_err(|e| format!("probe task join: {e}"))?;
    let (probed_res, probed_dur) = result?;
    let mut changed = false;
    let conn = db.lock();
    if need_res {
        if let Some(r) = probed_res {
            // Overwrite both empty AND filename-label values so
            // marketing labels get upgraded to raw WxH. The
            // `instr(resolution, 'x') = 0` clause skips upgrade
            // when the column already holds a WxH form (don't
            // overwrite legitimate values).
            let _ = conn.execute(
                "UPDATE library_files SET resolution = ?1
                 WHERE id = ?2
                   AND (resolution IS NULL OR resolution = '' OR instr(resolution, 'x') = 0)",
                params![r, file_id],
            );
            changed = true;
        }
    }
    if need_dur && probed_dur > 0 {
        let _ = conn.execute(
            "UPDATE library_identities SET duration_ms = ?1, last_updated_at = ?2
             WHERE id = ?3 AND (duration_ms = 0 OR duration_ms IS NULL)",
            params![probed_dur as i64, now_unix(), identity_id],
        );
        changed = true;
    }
    if changed {
        crate::log!(
            "library",
            "probe_file id={file_id}: filled missing res/dur (res_filled={}, dur_filled={})",
            need_res, need_dur
        );
    }
    Ok(changed)
}

/// Bulk-remove every file row currently flagged is_missing=1. Use case:
/// user manually deleted a bunch of files outside FVP (or via FVP's
/// trash flow followed by a rescan that confirmed they're gone), wants
/// to clean up the broken-link rows in one shot. Returns the count
/// removed so the UI can toast a confirmation. Orphan identities are
/// cascaded as a side effect (FK + the same post-delete sweep
/// library_remove_files uses).
#[tauri::command(async)]
pub fn library_remove_broken_links(db: State<'_, LibraryDb>) -> Result<u32, String> {
    let mut conn = db.lock();
    let tx = conn.transaction().map_err(|e| format!("tx: {e}"))?;
    let removed: u32 = tx
        .execute("DELETE FROM library_files WHERE is_missing = 1", [])
        .map_err(|e| format!("delete: {e}"))? as u32;
    let _ = tx.execute(
        "DELETE FROM library_identities
         WHERE id NOT IN (SELECT DISTINCT identity_id FROM library_files)",
        [],
    );
    tx.commit().map_err(|e| format!("commit: {e}"))?;
    crate::log!("library", "remove_broken_links: removed {removed} row(s)");
    Ok(removed)
}

// ── Roulette + suggestions + drift sentinel ─────────────────────────

/// Roulette: weighted random pick from the user-supplied candidate set.
/// `file_ids` is the queue the user dragged into the tool (empty → fall
/// back to the entire library). Returns the picked row, or None when the
/// pool is empty / all candidates are family-view-blocked.
///
/// Recency weighting biases toward not-recently-watched titles per the
/// directive. Series-momentum boost adds 110% to the next unwatched item
/// in any series with a recent watch.
#[tauri::command(async)]
pub fn library_roulette_pick(
    db: State<'_, LibraryDb>,
    file_ids: Vec<i64>,
    family_view_on: bool,
) -> Result<Option<LibraryRow>, String> {
    roulette_pick_core(&db, file_ids, family_view_on)
}

pub fn roulette_pick_core(
    db: &LibraryDb,
    file_ids: Vec<i64>,
    family_view_on: bool,
) -> Result<Option<LibraryRow>, String> {
    let all_rows = crate::library::index::list_files_with_identity(db)?;
    let conn = db.lock();
    let pool: Vec<(LibraryFile, LibraryIdentity)> = if file_ids.is_empty() {
        all_rows
    } else {
        let want: std::collections::HashSet<i64> = file_ids.into_iter().collect();
        all_rows
            .into_iter()
            .filter(|(f, _)| want.contains(&f.id))
            .collect()
    };
    let now = now_unix();

    // Pull last_suggested_at + suggest_skip_until_at for decay ramp +
    // explicit 3-month skip filter (same as the suggestion rail).
    let (last_suggested, skip_until): (HashMap<i64, i64>, HashMap<i64, i64>) = {
        let mut last_s: HashMap<i64, i64> = HashMap::new();
        let mut skip_u: HashMap<i64, i64> = HashMap::new();
        if let Ok(mut s) = conn.prepare(
            "SELECT id, last_suggested_at, suggest_skip_until_at FROM library_identities
              WHERE last_suggested_at IS NOT NULL OR suggest_skip_until_at IS NOT NULL",
        ) {
            if let Ok(rows) = s.query_map([], |r| {
                Ok((
                    r.get::<_, i64>(0)?,
                    r.get::<_, Option<i64>>(1)?,
                    r.get::<_, Option<i64>>(2)?,
                ))
            }) {
                for row in rows.flatten() {
                    if let Some(t) = row.1 {
                        last_s.insert(row.0, t);
                    }
                    if let Some(t) = row.2 {
                        skip_u.insert(row.0, t);
                    }
                }
            }
        }
        (last_s, skip_u)
    };
    let want_to_watch: std::collections::HashSet<i64> =
        load_want_to_watch_identity_ids(&conn);

    // Apply family-view filter + skip_until at the candidate-collection
    // stage so a family-mode or explicitly-skipped pick never lands by
    // random chance.
    let candidates: Vec<&(LibraryFile, LibraryIdentity)> = pool
        .iter()
        .filter(|(_, i)| {
            if family_view_on && i.non_family_friendly {
                return false;
            }
            if let Some(until) = skip_until.get(&i.id) {
                if *until > now {
                    return false;
                }
            }
            true
        })
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }

    // Per directive: series acts as a single entity for roulette
    // purposes. Group candidates into "spin units" — one per series,
    // one per standalone identity. Each unit's weight is the MAX recency
    // weight among its members. When a series unit wins, we then pick
    // the first-unwatched episode (oldest position) as the concrete
    // file to return — so "Hogan's Heroes" winning the spin actually
    // surfaces the next episode the user hasn't seen, not a random one.
    let series_membership = load_series_membership(&conn)?;

    #[derive(Clone, Copy)]
    enum SpinUnit {
        Standalone(i64), // file_id
        Series(i64),     // series_id
    }
    let mut unit_weights: HashMap<String, (SpinUnit, f64)> = HashMap::new();
    for (f, i) in candidates.iter() {
        let recency = suggestions::recency_weight(f.last_watched_at, now);
        let wtw_mult = if want_to_watch.contains(&i.id) {
            suggestions::WANT_TO_WATCH_WEIGHT_BOOST
        } else {
            1.0
        };
        // Suggestion-decay ramp: 0× for the first week after this
        // title was last suggested anywhere (rail, roulette, profile
        // nudge), ramping back to 1.0× over 10 weeks.
        let decay = suggestions::suggestion_decay_multiplier(
            last_suggested.get(&i.id).copied(),
            now,
        );
        let per_file = recency * wtw_mult * decay;
        let (key, unit) = match series_membership.get(&i.id) {
            Some((series_id, _)) => (format!("series:{series_id}"), SpinUnit::Series(*series_id)),
            None => (format!("file:{}", f.id), SpinUnit::Standalone(f.id)),
        };
        let entry = unit_weights.entry(key).or_insert((unit, 0.0));
        if per_file > entry.1 {
            entry.1 = per_file;
        }
    }

    // Apply the "next unwatched in series gets 110% boost when something
    // in that series was watched recently" rule at the SERIES-unit level.
    let files: Vec<LibraryFile> = candidates.iter().map(|(f, _)| (*f).clone()).collect();
    let identities_map: HashMap<i64, LibraryIdentity> =
        candidates.iter().map(|(_, i)| (i.id, (*i).clone())).collect();
    let boosted_identities: std::collections::HashSet<i64> =
        suggestions::next_in_recently_watched_series(
            &files,
            &identities_map,
            &series_membership,
            now,
        )
        .into_iter()
        .collect();
    let boosted_series: std::collections::HashSet<i64> = boosted_identities
        .iter()
        .filter_map(|id| series_membership.get(id).map(|(sid, _)| *sid))
        .collect();
    for (_, (unit, weight)) in unit_weights.iter_mut() {
        if let SpinUnit::Series(sid) = unit {
            if boosted_series.contains(sid) {
                *weight *= 1.10;
            }
        }
    }

    // Roulette over the spin units. We hand the picker an integer-keyed
    // vector so we can map back to the chosen unit by index.
    let units_vec: Vec<(SpinUnit, f64)> = unit_weights.into_values().collect();
    let weighted: Vec<(i64, f64)> = units_vec
        .iter()
        .enumerate()
        .map(|(idx, (_, w))| (idx as i64, *w))
        .collect();
    let mut rng = rand::rngs::StdRng::from_entropy();
    let pick_idx = match suggestions::weighted_pick(&mut rng, &weighted) {
        Some(i) => i as usize,
        None => return Ok(None),
    };
    let chosen = units_vec[pick_idx].0;
    let pick_file_id = match chosen {
        SpinUnit::Standalone(file_id) => file_id,
        SpinUnit::Series(series_id) => {
            // Pick the lowest-position UNWATCHED episode in the series.
            // Fall back to the lowest-position episode if every one is
            // watched (user wants to start over).
            let mut members: Vec<(&LibraryFile, &LibraryIdentity)> = candidates
                .iter()
                .filter(|(_, i)| {
                    series_membership
                        .get(&i.id)
                        .map(|(sid, _)| *sid == series_id)
                        .unwrap_or(false)
                })
                .map(|(f, i)| (f, i))
                .collect();
            members.sort_by_key(|(_, i)| {
                series_membership.get(&i.id).map(|(_, pos)| *pos).unwrap_or(0)
            });
            let next = members.iter().find(|(f, _)| !f.watched).copied();
            let fallback = members.first().copied();
            match next.or(fallback) {
                Some((f, _)) => f.id,
                None => return Ok(None),
            }
        }
    };
    // Record the picked file's identity as just-suggested so the
    // decay ramp blocks it from re-winning the next spin. Best-effort
    // - a roulette feel-bad of "I just got the same movie twice in a
    // row" is the symptom this fixes.
    if let Some((_, picked_identity)) = candidates.iter().find(|(f, _)| f.id == pick_file_id) {
        let _ = conn.execute(
            "UPDATE library_identities SET last_suggested_at = ?1 WHERE id = ?2",
            params![now, picked_identity.id],
        );
    }
    drop(conn);
    get_row_core(db, pick_file_id)
}

/// "Suggested Movie" — full-library weighted pick with don't-nag carve-out.
/// Honors the suggestion_dismissals table (a user-clicked "next" within
/// the last 7 days hides that title from rotation).
///
/// Two series-aware rules per directive:
///   - Until the user has watched at least `SERIES_WATCH_THRESHOLD` total
///     videos, series titles are excluded entirely (the user hasn't
///     established enough watching pattern for series recommendations to
///     feel earned).
///   - When we DO pick a title that belongs to a series, swap to the
///     closest-to-first-unwatched item in that series — the user almost
///     certainly wants the next chronological entry, not a random one.
#[tauri::command(async)]
pub fn library_suggest_next(
    db: State<'_, LibraryDb>,
    family_view_on: bool,
) -> Result<Option<LibraryRow>, String> {
    suggest_next_core(&db, family_view_on)
}

pub fn suggest_next_core(
    db: &LibraryDb,
    family_view_on: bool,
) -> Result<Option<LibraryRow>, String> {
    const SERIES_WATCH_THRESHOLD: i64 = 12;

    let all_rows = crate::library::index::list_files_with_identity(&db)?;
    let conn = db.lock();
    let now = now_unix();

    // Total watched videos (lifetime) — drives the series-exclusion gate.
    let total_watched: i64 = conn
        .query_row(
            "SELECT COUNT(*) FROM library_files WHERE watched = 1",
            [],
            |r| r.get(0),
        )
        .unwrap_or(0);
    let series_allowed = total_watched >= SERIES_WATCH_THRESHOLD;

    // Pull all dismissals up front so we don't query per-row.
    let mut stmt = conn
        .prepare("SELECT identity_id, dismissed_at FROM library_suggestion_dismissals")
        .map_err(|e| format!("prepare dismissals: {e}"))?;
    let dismissed: HashMap<i64, i64> = stmt
        .query_map([], |r| Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)?)))
        .and_then(|it| it.collect::<Result<Vec<_>, _>>())
        .unwrap_or_default()
        .into_iter()
        .collect();
    drop(stmt);

    // Pull last_suggested_at + suggest_skip_until_at for the decay
    // ramp and the explicit 3-month skip button. Two HashMaps so the
    // per-candidate filter/weight loop below stays O(N).
    let (last_suggested, skip_until): (HashMap<i64, i64>, HashMap<i64, i64>) = {
        let mut last_s: HashMap<i64, i64> = HashMap::new();
        let mut skip_u: HashMap<i64, i64> = HashMap::new();
        let mut s = match conn.prepare(
            "SELECT id, last_suggested_at, suggest_skip_until_at FROM library_identities
              WHERE last_suggested_at IS NOT NULL OR suggest_skip_until_at IS NOT NULL",
        ) {
            Ok(s) => s,
            Err(_) => return Err("prepare suggestion-memory: failed".into()),
        };
        let it = s.query_map([], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, Option<i64>>(1)?,
                r.get::<_, Option<i64>>(2)?,
            ))
        });
        if let Ok(rows) = it {
            for row in rows.flatten() {
                let (id, last_s_opt, skip_u_opt) = row;
                if let Some(t) = last_s_opt {
                    last_s.insert(id, t);
                }
                if let Some(t) = skip_u_opt {
                    skip_u.insert(id, t);
                }
            }
        }
        (last_s, skip_u)
    };

    // Want-to-Watch collection memberships → set of identity_ids that
    // get the WANT_TO_WATCH_WEIGHT_BOOST multiplier below.
    let want_to_watch: std::collections::HashSet<i64> =
        load_want_to_watch_identity_ids(&conn);

    let series_membership = load_series_membership(&conn)?;
    // identity_id → series_id for quick lookup during filtering / swap.
    let identity_to_series: HashMap<i64, i64> = series_membership
        .iter()
        .map(|(id, (series_id, _))| (*id, *series_id))
        .collect();

    let candidates: Vec<&(LibraryFile, LibraryIdentity)> = all_rows
        .iter()
        .filter(|(f, i)| {
            if family_view_on && i.non_family_friendly {
                return false;
            }
            if suggestions::is_recently_dismissed(dismissed.get(&i.id).copied(), now) {
                return false;
            }
            // 'Skip and don't suggest for N months' from the rail button.
            if let Some(until) = skip_until.get(&i.id) {
                if *until > now {
                    return false;
                }
            }
            // Don't suggest titles the user just watched (within 24h).
            if let Some(t) = f.last_watched_at {
                if now - t < 86_400 {
                    return false;
                }
            }
            // Series gate: until threshold met, exclude every series member.
            if !series_allowed && identity_to_series.contains_key(&i.id) {
                return false;
            }
            true
        })
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }

    let files: Vec<LibraryFile> = candidates.iter().map(|(f, _)| f.clone()).collect();
    let identities_map: HashMap<i64, LibraryIdentity> =
        candidates.iter().map(|(_, i)| (i.id, i.clone())).collect();
    let series_boosts: std::collections::HashSet<i64> =
        suggestions::next_in_recently_watched_series(
            &files,
            &identities_map,
            &series_membership,
            now,
        )
        .into_iter()
        .collect();

    let weighted: Vec<(i64, f64)> = candidates
        .iter()
        .map(|(f, i)| {
            let base = suggestions::recency_weight(f.last_watched_at, now);
            let after_series = if series_boosts.contains(&i.id) { base * 1.10 } else { base };
            let after_wtw = if want_to_watch.contains(&i.id) {
                after_series * suggestions::WANT_TO_WATCH_WEIGHT_BOOST
            } else {
                after_series
            };
            // Suggestion-decay ramp: 0× for first week after being
            // suggested, ramping back to 1.0× over the following 10
            // weeks. Multiplied LAST so it dominates - a freshly
            // suggested wishlisted comeback-bonus title still hits 0×.
            let decay = suggestions::suggestion_decay_multiplier(
                last_suggested.get(&i.id).copied(),
                now,
            );
            (f.id, after_wtw * decay)
        })
        .collect();

    let mut rng = rand::rngs::StdRng::from_entropy();
    let mut pick_file_id = match suggestions::weighted_pick(&mut rng, &weighted) {
        Some(id) => id,
        None => return Ok(None),
    };

    // Series-swap: if the picked file belongs to a series, jump to the
    // closest-to-first unwatched item in that series.
    if let Some((_, picked_identity)) =
        candidates.iter().find(|(f, _)| f.id == pick_file_id)
    {
        if let Some(series_id) = identity_to_series.get(&picked_identity.id).copied() {
            // Gather all files in that series, sorted by position. Pick
            // the lowest-position unwatched file as the "next" suggestion.
            let mut members: Vec<(i64, i64, bool)> = all_rows
                .iter()
                .filter_map(|(f, i)| {
                    identity_to_series.get(&i.id).and_then(|sid| {
                        if *sid == series_id {
                            // (file_id, position-in-series, watched)
                            let pos = series_membership
                                .get(&i.id)
                                .map(|(_, p)| *p)
                                .unwrap_or(0);
                            Some((f.id, pos, f.watched))
                        } else {
                            None
                        }
                    })
                })
                .collect();
            members.sort_by_key(|(_, pos, _)| *pos);
            if let Some(first_unwatched) =
                members.iter().find(|(_, _, watched)| !*watched)
            {
                if first_unwatched.0 != pick_file_id {
                    crate::log!(
                        "library:suggest",
                        "series-swap: picked file {} (series {}) → switching to first-unwatched file {}",
                        pick_file_id, series_id, first_unwatched.0
                    );
                    pick_file_id = first_unwatched.0;
                }
            }
        }
    }
    // Record the chosen identity's last_suggested_at = now. The
    // decay multiplier kicks in on the next call; this is what
    // makes the engine not keep surfacing the same handful of
    // titles every refresh. Best-effort: a failed write here just
    // means the next refresh might re-suggest it sooner than
    // intended - not catastrophic.
    if let Some((_, picked_identity)) =
        candidates.iter().find(|(f, _)| f.id == pick_file_id)
    {
        let _ = conn.execute(
            "UPDATE library_identities SET last_suggested_at = ?1 WHERE id = ?2",
            params![now, picked_identity.id],
        );
    }
    drop(conn);
    get_row_core(db, pick_file_id)
}

/// Load identity_ids that are members of the auto-managed "Want to
/// Watch" collection (case-insensitive name match - so a user who
/// manually renamed an existing collection to that name still gets
/// the boost). Returns empty set if no such collection exists.
fn load_want_to_watch_identity_ids(
    conn: &rusqlite::Connection,
) -> std::collections::HashSet<i64> {
    let mut stmt = match conn.prepare(
        "SELECT ci.identity_id
           FROM library_collection_items ci
           JOIN library_collections c ON c.id = ci.collection_id
          WHERE LOWER(c.name) = LOWER(?1)",
    ) {
        Ok(s) => s,
        Err(_) => return std::collections::HashSet::new(),
    };
    let rows = stmt.query_map(
        params![suggestions::WANT_TO_WATCH_COLLECTION_NAME],
        |r| r.get::<_, i64>(0),
    );
    match rows {
        Ok(it) => it.flatten().collect(),
        Err(_) => std::collections::HashSet::new(),
    }
}

/// "Next" button on the suggestion — record this identity as dismissed
/// for the next 7 days so we don't surface it again immediately.
#[tauri::command(async)]
pub fn library_dismiss_suggestion(
    db: State<'_, LibraryDb>,
    identity_id: i64,
) -> Result<(), String> {
    let now = now_unix();
    let conn = db.lock();
    conn.execute(
        "INSERT INTO library_suggestion_dismissals(identity_id, dismissed_at)
         VALUES (?1, ?2)
         ON CONFLICT(identity_id) DO UPDATE SET dismissed_at = excluded.dismissed_at",
        params![identity_id, now],
    )
    .map_err(|e| format!("dismiss: {e}"))?;
    Ok(())
}

/// 'Skip and don't suggest for N months' button on the suggestion
/// rail. Hard-stops the engine from surfacing this identity until
/// `now + months * 30 days`. After the window expires the normal
/// decay multiplier resumes (and by then it's already been months
/// of zero exposure, so the ramp is at 100% - the title returns to
/// full eligibility immediately).
#[tauri::command(async)]
pub fn library_skip_suggestion_for_months(
    db: State<'_, LibraryDb>,
    identity_id: i64,
    months: i64,
) -> Result<(), String> {
    let m = months.clamp(1, 60); // sanity bound: 1 month to 5 years
    let until = now_unix() + m * 30 * 86_400;
    let conn = db.lock();
    conn.execute(
        "UPDATE library_identities SET suggest_skip_until_at = ?1 WHERE id = ?2",
        params![until, identity_id],
    )
    .map_err(|e| format!("skip_for_months: {e}"))?;
    crate::log!(
        "library:suggest",
        "skip-for-{m}-months: identity={identity_id} until_unix={until}"
    );
    Ok(())
}

/// Add an identity to the auto-managed 'Want to Watch' collection.
/// Idempotent: creates the collection on first use, then INSERT OR
/// IGNORE so re-clicking the same tile is a no-op. The suggestion
/// engines pick up the membership via load_want_to_watch_identity_ids
/// and apply a 3× boost. Returns the collection_id so the frontend
/// can navigate into it if the user wants.
#[tauri::command(async)]
pub fn library_add_to_want_to_watch(
    db: State<'_, LibraryDb>,
    identity_id: i64,
) -> Result<i64, String> {
    let conn = db.lock();
    // Look up existing collection by name (case-insensitive).
    let existing: Option<i64> = conn
        .query_row(
            "SELECT id FROM library_collections
              WHERE LOWER(name) = LOWER(?1)
              ORDER BY id ASC LIMIT 1",
            params![suggestions::WANT_TO_WATCH_COLLECTION_NAME],
            |r| r.get(0),
        )
        .ok();
    let collection_id = if let Some(id) = existing {
        id
    } else {
        let now = now_unix();
        conn.execute(
            "INSERT INTO library_collections(name, created_at) VALUES (?1, ?2)",
            params![suggestions::WANT_TO_WATCH_COLLECTION_NAME, now],
        )
        .map_err(|e| format!("create want-to-watch: {e}"))?;
        let new_id = conn.last_insert_rowid();
        crate::log!(
            "library",
            "auto-created \"{}\" collection (id={new_id}) - first wishlist click",
            suggestions::WANT_TO_WATCH_COLLECTION_NAME
        );
        new_id
    };
    // Append at the end. INSERT OR IGNORE handles re-clicks gracefully.
    let next_position: i64 = conn
        .query_row(
            "SELECT COALESCE(MAX(position), -1) + 1 FROM library_collection_items WHERE collection_id = ?1",
            params![collection_id],
            |r| r.get(0),
        )
        .unwrap_or(0);
    conn.execute(
        "INSERT OR IGNORE INTO library_collection_items(collection_id, identity_id, position)
         VALUES (?1, ?2, ?3)",
        params![collection_id, identity_id, next_position],
    )
    .map_err(|e| format!("add to want-to-watch: {e}"))?;
    crate::log!(
        "library",
        "want-to-watch + identity_id={identity_id} → collection {collection_id}"
    );
    Ok(collection_id)
}

/// Profile Creator nudge: pick the most "obvious next candidate" for a
/// new profile. V1 heuristic: pick a random priority-for-profile title;
/// if none, pick a random un-profiled title that the user hasn't
/// explicitly marked as no-profile-necessary. Bonus weight to titles
/// sharing genres with existing profiled titles (signal that the user
/// invests time on this kind of movie).
#[tauri::command(async)]
pub fn library_profile_creator_suggest(
    db: State<'_, LibraryDb>,
    family_view_on: bool,
) -> Result<Option<LibraryRow>, String> {
    profile_creator_suggest_core(&db, family_view_on)
}

pub fn profile_creator_suggest_core(
    db: &LibraryDb,
    family_view_on: bool,
) -> Result<Option<LibraryRow>, String> {
    let all_rows = crate::library::index::list_files_with_identity(&db)?;
    // Read has_free_sibling for every file in ONE query — avoids the
    // per-row fs::read_dir that older versions of this command did.
    let sibling: std::collections::HashMap<i64, bool> = {
        let conn = db.lock();
        let mut stmt = conn
            .prepare(
                "SELECT id, COALESCE(has_free_sibling, 0) FROM library_files",
            )
            .map_err(|e| format!("prepare hfs: {e}"))?;
        let it = stmt
            .query_map([], |r| {
                Ok((r.get::<_, i64>(0)?, r.get::<_, i64>(1)? != 0))
            })
            .map_err(|e| format!("query hfs: {e}"))?;
        it.filter_map(|x| x.ok()).collect()
    };

    let has_profile = |f: &LibraryFile| sibling.get(&f.id).copied().unwrap_or(false);

    // Compute the "profiled genre" set from the rows whose folder has a .free.
    let profiled_genres: std::collections::HashSet<String> = all_rows
        .iter()
        .filter(|(f, _)| has_profile(f))
        .flat_map(|(_, i)| i.genres.iter().cloned().map(|g| g.to_lowercase()))
        .collect();

    let candidates: Vec<&(LibraryFile, LibraryIdentity)> = all_rows
        .iter()
        .filter(|(f, i)| {
            if family_view_on && i.non_family_friendly {
                return false;
            }
            if i.no_profile_necessary {
                return false;
            }
            !has_profile(f)
        })
        .collect();
    if candidates.is_empty() {
        return Ok(None);
    }
    // Priority-for-profile titles → flat 5.0 weight (huge boost). Genre
    // overlap → 2.0× per matching profiled genre, capped at 3 matches.
    let weighted: Vec<(i64, f64)> = candidates
        .iter()
        .map(|(_, i)| {
            let mut w = 1.0;
            if i.priority_for_profile {
                w *= 5.0;
            }
            let matches = i
                .genres
                .iter()
                .filter(|g| profiled_genres.contains(&g.to_lowercase()))
                .take(3)
                .count();
            w *= 1.0 + (matches as f64) * 1.0;
            (i.id, w)
        })
        .collect();
    let mut rng = rand::rngs::StdRng::from_entropy();
    let pick_identity = match suggestions::weighted_pick(&mut rng, &weighted) {
        Some(id) => id,
        None => return Ok(None),
    };
    // pick_identity is the IDENTITY id; find the first file pointing to it.
    let file_id = candidates
        .iter()
        .find(|(_, i)| i.id == pick_identity)
        .map(|(f, _)| f.id);
    let Some(fid) = file_id else { return Ok(None) };
    get_row_core(db, fid)
}

/// Acknowledge / clear the drift warning on a file — user reviewed and
/// the profile still aligns (or they updated it). Resets `drift_warning`
/// to 0; the next re-fingerprint with a different content hash would
/// flip it back on.
#[tauri::command(async)]
pub fn library_clear_drift_warning(
    db: State<'_, LibraryDb>,
    file_id: i64,
) -> Result<(), String> {
    let conn = db.lock();
    conn.execute(
        "UPDATE library_files SET drift_warning = 0 WHERE id = ?1",
        params![file_id],
    )
    .map_err(|e| format!("clear drift: {e}"))?;
    Ok(())
}

/// Per-day watch / open bucket. `day` is "YYYY-MM-DD" in local time so
/// the bar charts read intuitively (no UTC-vs-local fencepost arguments).
#[derive(Debug, serde::Serialize)]
pub struct AnalyticsDailyBucket {
    pub day: String,
    pub opens: i64,
    /// Distinct file_ids opened that day.
    pub distinct_files: i64,
    /// Cumulative end_progress_ms across all "progress" events that day.
    pub watched_ms: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct AnalyticsTopRow {
    pub identity_id: i64,
    pub movie_title: Option<String>,
    pub opens: i64,
    pub watched_ms: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct AnalyticsTagSlice {
    pub tag: String,
    pub opens: i64,
    pub distinct_files: i64,
}

#[derive(Debug, serde::Serialize)]
pub struct AnalyticsSeriesProgress {
    pub series_id: i64,
    pub name: String,
    pub has_seasons: bool,
    pub total_episodes: i64,
    pub watched_episodes: i64,
    /// Most recently watched season — surfaced as "Season N" alongside
    /// the overall series progress. None when no seasons defined or
    /// when no episode of this series was opened in the window.
    pub current_season: Option<i64>,
    pub current_season_total: i64,
    pub current_season_watched: i64,
    /// Unix seconds of the latest 'opened' event for any episode in
    /// the series within the window — used both to sort the list and
    /// to render a "last watched X ago" line.
    pub last_watched_at: Option<i64>,
}

#[derive(Debug, serde::Serialize)]
pub struct AnalyticsSnapshot {
    /// Time-bucketed daily series, oldest → newest.
    pub daily: Vec<AnalyticsDailyBucket>,
    /// Top-N most-watched movies in the window.
    pub top_movies: Vec<AnalyticsTopRow>,
    /// Tag-sliced summary in the window.
    pub by_tag: Vec<AnalyticsTagSlice>,
    /// Per-series progress. Only includes series the user has touched
    /// within the window — empty when no series have any opens.
    pub series_progress: Vec<AnalyticsSeriesProgress>,
    /// Total opens and watched_ms in the window — pre-aggregated so the
    /// UI doesn't have to sum the daily series.
    pub total_opens: i64,
    pub total_watched_ms: i64,
    pub total_distinct_files: i64,
    /// Echo of the actual window bounds the snapshot covers (unix
    /// seconds). Useful for the UI when the bounds were computed
    /// server-side from a days parameter.
    pub window_start_unix: i64,
    pub window_end_unix: i64,
}

/// Analytics rollup over a window. Accepts either:
///   - `days` alone (recent rolling window of N days from now), OR
///   - explicit `start_unix` + `end_unix` for a custom date range.
/// When both are provided the explicit range wins.
#[tauri::command(async)]
pub fn library_analytics(
    db: State<'_, LibraryDb>,
    days: i64,
    tag: Option<String>,
    start_unix: Option<i64>,
    end_unix: Option<i64>,
    family_view_on: Option<bool>,
) -> Result<AnalyticsSnapshot, String> {
    analytics_core(&db, days, tag, start_unix, end_unix, family_view_on.unwrap_or(false))
}

pub fn analytics_core(
    db: &LibraryDb,
    days: i64,
    tag: Option<String>,
    start_unix: Option<i64>,
    end_unix: Option<i64>,
    family_view_on: bool,
) -> Result<AnalyticsSnapshot, String> {
    let now = now_unix();
    // Family View: leave non-family-friendly titles out of every widget
    // (directive: "All tools should respect this").
    let nff: i64 = if family_view_on { 1 } else { 0 };
    // Resolve the window. Custom dates beat the days parameter. We
    // accept either bound being None: missing-start defaults to N
    // days back from end, missing-end defaults to now.
    let (cutoff, end_at) = match (start_unix, end_unix) {
        (Some(s), Some(e)) if e > s => (s, e),
        (Some(s), None) => (s, now),
        (None, Some(e)) => {
            let days_clamped = days.clamp(1, 365 * 5);
            (e - days_clamped * 86_400, e)
        }
        _ => {
            let days_clamped = days.clamp(1, 365 * 5);
            (now - days_clamped * 86_400, now)
        }
    };
    let conn = db.lock();

    // Daily buckets — group by local date. SQLite's strftime+'unixepoch'
    // gives UTC; we apply 'localtime' so the grouping matches the user's
    // wall clock.
    let mut daily_stmt = conn
        .prepare(
            r#"
            SELECT strftime('%Y-%m-%d', started_at, 'unixepoch', 'localtime') AS day,
                   SUM(CASE WHEN event_type = 'opened' THEN 1 ELSE 0 END) AS opens,
                   COUNT(DISTINCT file_id) AS distinct_files,
                   SUM(CASE WHEN event_type = 'progress' THEN COALESCE(end_progress_ms, 0) ELSE 0 END) AS watched_ms
            FROM library_watch_log
            WHERE started_at >= ?1
              AND started_at <= ?3
              AND (?2 IS NULL OR file_id IN (
                  SELECT lf.id FROM library_files lf
                  JOIN library_tags lt ON lt.identity_id = lf.identity_id
                  WHERE LOWER(lt.tag) = LOWER(?2)
              ))
              AND (?4 = 0 OR file_id NOT IN (
                  SELECT lf.id FROM library_files lf
                  JOIN library_identities li ON li.id = lf.identity_id
                  WHERE li.non_family_friendly != 0
              ))
            GROUP BY day
            ORDER BY day ASC
            "#,
        )
        .map_err(|e| format!("prepare daily: {e}"))?;
    let daily_rows = daily_stmt
        .query_map(params![cutoff, tag.as_deref(), end_at, nff], |r| {
            Ok(AnalyticsDailyBucket {
                day: r.get(0)?,
                opens: r.get(1).unwrap_or_default(),
                distinct_files: r.get(2).unwrap_or_default(),
                watched_ms: r.get(3).unwrap_or_default(),
            })
        })
        .map_err(|e| format!("query daily: {e}"))?;
    let daily: Vec<AnalyticsDailyBucket> = daily_rows
        .filter_map(|r| r.ok())
        .collect();

    let total_opens: i64 = daily.iter().map(|d| d.opens).sum();
    let total_watched_ms: i64 = daily.iter().map(|d| d.watched_ms).sum();
    let total_distinct_files: i64 = {
        // Distinct across the whole window — can't just sum the daily
        // figure since the same file could appear on multiple days.
        let mut stmt = conn
            .prepare(
                r#"
                SELECT COUNT(DISTINCT file_id) FROM library_watch_log
                WHERE started_at >= ?1
                  AND started_at <= ?3
                  AND (?2 IS NULL OR file_id IN (
                      SELECT lf.id FROM library_files lf
                      JOIN library_tags lt ON lt.identity_id = lf.identity_id
                      WHERE LOWER(lt.tag) = LOWER(?2)
                  ))
                  AND (?4 = 0 OR file_id NOT IN (
                      SELECT lf.id FROM library_files lf
                      JOIN library_identities li ON li.id = lf.identity_id
                      WHERE li.non_family_friendly != 0
                  ))
                "#,
            )
            .map_err(|e| format!("prepare distinct: {e}"))?;
        stmt.query_row(params![cutoff, tag.as_deref(), end_at, nff], |r| {
            r.get::<_, i64>(0)
        })
        .unwrap_or_default()
    };

    let mut top_stmt = conn
        .prepare(
            r#"
            SELECT li.id, li.movie_title,
                   SUM(CASE WHEN lwl.event_type = 'opened' THEN 1 ELSE 0 END) AS opens,
                   SUM(CASE WHEN lwl.event_type = 'progress' THEN COALESCE(lwl.end_progress_ms, 0) ELSE 0 END) AS watched_ms
            FROM library_watch_log lwl
            JOIN library_files lf ON lf.id = lwl.file_id
            JOIN library_identities li ON li.id = lf.identity_id
            WHERE lwl.started_at >= ?1
              AND lwl.started_at <= ?3
              AND (?2 IS NULL OR lf.id IN (
                  SELECT lf2.id FROM library_files lf2
                  JOIN library_tags lt ON lt.identity_id = lf2.identity_id
                  WHERE LOWER(lt.tag) = LOWER(?2)
              ))
              AND (?4 = 0 OR li.non_family_friendly = 0)
            GROUP BY li.id
            ORDER BY (opens + watched_ms / 60000) DESC
            LIMIT 10
            "#,
        )
        .map_err(|e| format!("prepare top: {e}"))?;
    let top_movies: Vec<AnalyticsTopRow> = top_stmt
        .query_map(params![cutoff, tag.as_deref(), end_at, nff], |r| {
            Ok(AnalyticsTopRow {
                identity_id: r.get(0)?,
                movie_title: r.get(1).ok(),
                opens: r.get(2).unwrap_or_default(),
                watched_ms: r.get(3).unwrap_or_default(),
            })
        })
        .map_err(|e| format!("query top: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    let mut tag_stmt = conn
        .prepare(
            r#"
            SELECT lt.tag AS name,
                   SUM(CASE WHEN lwl.event_type = 'opened' THEN 1 ELSE 0 END) AS opens,
                   COUNT(DISTINCT lwl.file_id) AS distinct_files
            FROM library_watch_log lwl
            JOIN library_files lf ON lf.id = lwl.file_id
            JOIN library_tags lt ON lt.identity_id = lf.identity_id
            JOIN library_identities li ON li.id = lf.identity_id
            WHERE lwl.started_at >= ?1
              AND lwl.started_at <= ?2
              AND (?3 = 0 OR li.non_family_friendly = 0)
            GROUP BY lt.tag
            ORDER BY opens DESC
            LIMIT 20
            "#,
        )
        .map_err(|e| format!("prepare tag: {e}"))?;
    let by_tag: Vec<AnalyticsTagSlice> = tag_stmt
        .query_map(params![cutoff, end_at, nff], |r| {
            Ok(AnalyticsTagSlice {
                tag: r.get(0)?,
                opens: r.get(1).unwrap_or_default(),
                distinct_files: r.get(2).unwrap_or_default(),
            })
        })
        .map_err(|e| format!("query tag: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    let series_progress = compute_series_progress(&conn, cutoff, end_at, family_view_on).unwrap_or_default();

    Ok(AnalyticsSnapshot {
        daily,
        top_movies,
        by_tag,
        series_progress,
        total_opens,
        total_watched_ms,
        total_distinct_files,
        window_start_unix: cutoff,
        window_end_unix: end_at,
    })
}

/// Per-series watch progress, scoped to a [cutoff, end_at] window.
/// Only includes series the user has opened at least one episode of
/// within the window. Ordered most-recently-touched first.
fn compute_series_progress(
    conn: &rusqlite::Connection,
    cutoff: i64,
    end_at: i64,
    family_view_on: bool,
) -> Result<Vec<AnalyticsSeriesProgress>, String> {
    let nff: i64 = if family_view_on { 1 } else { 0 };
    // First: which series have ANY opened event in the window, and
    // what was the most recent watch time?
    let mut series_stmt = conn
        .prepare(
            r#"
            SELECT s.id, s.name, s.has_seasons,
                   MAX(lwl.started_at) AS last_watched_at
            FROM library_series s
            JOIN library_series_items lsi ON lsi.series_id = s.id
            JOIN library_files lf ON lf.identity_id = lsi.identity_id
            JOIN library_watch_log lwl ON lwl.file_id = lf.id
            JOIN library_identities li ON li.id = lf.identity_id
            WHERE lwl.event_type = 'opened'
              AND lwl.started_at >= ?1
              AND lwl.started_at <= ?2
              AND (?3 = 0 OR (s.non_family_friendly = 0 AND li.non_family_friendly = 0))
            GROUP BY s.id
            ORDER BY last_watched_at DESC
            "#,
        )
        .map_err(|e| format!("prepare series_progress: {e}"))?;
    let series_rows: Vec<(i64, String, bool, Option<i64>)> = series_stmt
        .query_map(params![cutoff, end_at, nff], |r| {
            Ok((
                r.get::<_, i64>(0)?,
                r.get::<_, String>(1)?,
                r.get::<_, i64>(2)? != 0,
                r.get::<_, Option<i64>>(3)?,
            ))
        })
        .map_err(|e| format!("query series_progress: {e}"))?
        .filter_map(|r| r.ok())
        .collect();

    if series_rows.is_empty() {
        return Ok(Vec::new());
    }

    let mut out = Vec::with_capacity(series_rows.len());
    for (series_id, name, has_seasons, last_watched_at) in series_rows {
        // Total episodes in the series (across all seasons).
        let total_episodes: i64 = conn
            .query_row(
                "SELECT COUNT(*) FROM library_series_items WHERE series_id = ?1",
                params![series_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        // Distinct episodes the user has watched within the window.
        let watched_episodes: i64 = conn
            .query_row(
                r#"
                SELECT COUNT(DISTINCT lsi.identity_id)
                FROM library_series_items lsi
                JOIN library_files lf ON lf.identity_id = lsi.identity_id
                JOIN library_watch_log lwl ON lwl.file_id = lf.id
                WHERE lsi.series_id = ?1
                  AND lwl.event_type = 'opened'
                  AND lwl.started_at >= ?2
                  AND lwl.started_at <= ?3
                "#,
                params![series_id, cutoff, end_at],
                |r| r.get(0),
            )
            .unwrap_or(0);
        // "Current season" = the season whose most-recent watched
        // episode was the most-recent overall. Only meaningful when
        // the series has discrete seasons.
        let mut current_season: Option<i64> = None;
        let mut current_season_total: i64 = 0;
        let mut current_season_watched: i64 = 0;
        if has_seasons {
            current_season = conn
                .query_row(
                    r#"
                    SELECT lsi.season
                    FROM library_series_items lsi
                    JOIN library_files lf ON lf.identity_id = lsi.identity_id
                    JOIN library_watch_log lwl ON lwl.file_id = lf.id
                    WHERE lsi.series_id = ?1
                      AND lsi.season IS NOT NULL
                      AND lwl.event_type = 'opened'
                      AND lwl.started_at >= ?2
                      AND lwl.started_at <= ?3
                    ORDER BY lwl.started_at DESC
                    LIMIT 1
                    "#,
                    params![series_id, cutoff, end_at],
                    |r| r.get::<_, Option<i64>>(0),
                )
                .unwrap_or(None);
            if let Some(season_num) = current_season {
                current_season_total = conn
                    .query_row(
                        "SELECT COUNT(*) FROM library_series_items WHERE series_id = ?1 AND season = ?2",
                        params![series_id, season_num],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
                current_season_watched = conn
                    .query_row(
                        r#"
                        SELECT COUNT(DISTINCT lsi.identity_id)
                        FROM library_series_items lsi
                        JOIN library_files lf ON lf.identity_id = lsi.identity_id
                        JOIN library_watch_log lwl ON lwl.file_id = lf.id
                        WHERE lsi.series_id = ?1
                          AND lsi.season = ?2
                          AND lwl.event_type = 'opened'
                          AND lwl.started_at >= ?3
                          AND lwl.started_at <= ?4
                        "#,
                        params![series_id, season_num, cutoff, end_at],
                        |r| r.get(0),
                    )
                    .unwrap_or(0);
            }
        }
        out.push(AnalyticsSeriesProgress {
            series_id,
            name,
            has_seasons,
            total_episodes,
            watched_episodes,
            current_season,
            current_season_total,
            current_season_watched,
            last_watched_at,
        });
    }
    Ok(out)
}

fn load_series_membership(
    conn: &rusqlite::Connection,
) -> Result<HashMap<i64, (i64, i64)>, String> {
    let mut stmt = conn
        .prepare("SELECT identity_id, series_id, position FROM library_series_items")
        .map_err(|e| format!("prepare series mem: {e}"))?;
    let rows = stmt
        .query_map([], |r| {
            Ok((r.get::<_, i64>(0)?, (r.get::<_, i64>(1)?, r.get::<_, i64>(2)?)))
        })
        .map_err(|e| format!("query series mem: {e}"))?;
    let mut out = HashMap::new();
    for row in rows {
        let (id, pair) = row.map_err(|e| format!("series mem row: {e}"))?;
        out.insert(id, pair);
    }
    Ok(out)
}

fn row_from(r: &rusqlite::Row<'_>) -> (LibraryFile, LibraryIdentity) {
    let file = LibraryFile {
        id: r.get(0).unwrap_or_default(),
        path: r.get(1).unwrap_or_default(),
        watched_folder_id: r.get(2).unwrap_or_default(),
        identity_id: r.get(3).unwrap_or_default(),
        size_bytes: r.get(4).unwrap_or_default(),
        modified_unix: r.get(5).unwrap_or_default(),
        resolution: r.get(6).ok(),
        codec: r.get(7).ok(),
        is_missing: r.get::<_, i64>(8).unwrap_or_default() != 0,
        watch_progress_ms: r.get(9).unwrap_or_default(),
        last_watched_at: r.get(10).ok(),
        watched: r.get::<_, i64>(11).unwrap_or_default() != 0,
        added_at: r.get(12).unwrap_or_default(),
        drift_warning: r.get::<_, i64>(13).unwrap_or_default() != 0,
        // Appended at SELECT index 43 (see list_files_with_identity).
        has_free_sibling: r.get::<_, Option<i64>>(43).ok().flatten().map(|v| v != 0),
        has_subtitle: r.get::<_, Option<i64>>(48).ok().flatten().map(|v| v != 0),
        profile_complete: r.get::<_, i64>(52).unwrap_or_default() != 0,
    };
    let movie_stars: Vec<String> = r
        .get::<_, Option<String>>(23)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let genres: Vec<String> = r
        .get::<_, Option<String>>(24)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default();
    let identity = LibraryIdentity {
        id: r.get(14).unwrap_or_default(),
        cheap_fingerprint: r.get(15).unwrap_or_default(),
        strong_fingerprint: r.get(16).ok(),
        duration_ms: r.get(17).unwrap_or_default(),
        tmdb_id: r.get(18).ok(),
        movie_title: r.get(19).ok(),
        movie_year: r.get(20).ok(),
        movie_director: r.get(21).ok(),
        movie_plot: r.get(22).ok(),
        movie_stars,
        genres,
        mpaa_rating: r.get(25).ok(),
        imdb_id: r.get(26).ok(),
        imdb_rating: r.get(27).ok(),
        poster_url: r.get(28).ok(),
        poster_local_path: crate::library::poster_cache::resolve_for_device(r.get(29).ok()),
        custom_thumbnail_path: r.get(30).ok(),
        notes: r.get(31).ok(),
        family_rating: r.get(32).ok(),
        non_family_friendly: r.get::<_, i64>(33).unwrap_or_default() != 0,
        priority_for_profile: r.get::<_, i64>(34).unwrap_or_default() != 0,
        no_profile_necessary: r.get::<_, i64>(35).unwrap_or_default() != 0,
        manual_title: r.get::<_, i64>(36).unwrap_or_default() != 0,
        manual_year: r.get::<_, i64>(37).unwrap_or_default() != 0,
        manual_thumbnail: r.get::<_, i64>(38).unwrap_or_default() != 0,
        manual_director: r.get::<_, i64>(39).unwrap_or_default() != 0,
        manual_plot: r.get::<_, i64>(40).unwrap_or_default() != 0,
        first_seen_at: r.get(41).unwrap_or_default(),
        last_updated_at: r.get(42).unwrap_or_default(),
        maps_filtered_tier: r.get(44).ok(),
        maps_filtered_summary: r.get(45).ok(),
        maps_unfiltered_tier: r.get(46).ok(),
        maps_unfiltered_summary: r.get(47).ok(),
        is_3d: r.get::<_, i64>(49).unwrap_or_default() != 0,
        is_extended: r.get::<_, i64>(50).unwrap_or_default() != 0,
        is_documentary: r.get::<_, i64>(51).unwrap_or_default() != 0,
        is_background: r.get::<_, i64>(53).unwrap_or_default() != 0,
    };
    (file, identity)
}

/// Best-effort: parse a resolution string from the filename. Most
/// curated libraries embed it as "1080p", "720p", "4K", "2160p", etc.
/// Returns a canonical "WIDTHxHEIGHT" string (e.g. "1920x1080") on hit,
/// None otherwise. Used as a stopgap until we wire a real video probe.
pub fn parse_resolution_from_filename(path: &str) -> Option<String> {
    let lower = path.to_lowercase();
    // Explicit WxH ("1920x1080") — pull the first one we find.
    if let Some(m) = regex_lite_capture(&lower, r"(\d{3,4})x(\d{3,4})") {
        let (w, h) = m;
        if (640..=7680).contains(&w) && (360..=4320).contains(&h) {
            return Some(format!("{w}x{h}"));
        }
    }
    // Resolution tags. Order matters: "2160p" must beat "1080p" etc.
    let tags: &[(&str, &str)] = &[
        ("4320p", "7680x4320"),
        ("8k", "7680x4320"),
        ("2160p", "3840x2160"),
        ("4k", "3840x2160"),
        ("1440p", "2560x1440"),
        ("2k", "2048x1080"),
        ("1080p", "1920x1080"),
        ("1080i", "1920x1080"),
        ("720p", "1280x720"),
        ("720i", "1280x720"),
        ("576p", "1024x576"),
        ("480p", "854x480"),
        ("360p", "640x360"),
        ("240p", "426x240"),
    ];
    for (tag, res) in tags {
        if lower.contains(tag) {
            return Some((*res).to_string());
        }
    }
    None
}

/// Minimal regex-free capture helper for the "WxH" pattern used by
/// parse_resolution_from_filename. Avoids a regex dep for one call site.
fn regex_lite_capture(s: &str, _pat: &str) -> Option<(u32, u32)> {
    // We only need ONE pattern (\d{3,4})x(\d{3,4}), so hand-roll it.
    let bytes = s.as_bytes();
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i].is_ascii_digit() {
            let start = i;
            while i < bytes.len() && bytes[i].is_ascii_digit() {
                i += 1;
            }
            let w_len = i - start;
            if (3..=4).contains(&w_len) && i < bytes.len() && bytes[i] == b'x' {
                let after_x = i + 1;
                let mut j = after_x;
                while j < bytes.len() && bytes[j].is_ascii_digit() {
                    j += 1;
                }
                let h_len = j - after_x;
                if (3..=4).contains(&h_len) {
                    let w = std::str::from_utf8(&bytes[start..i])
                        .ok()
                        .and_then(|s| s.parse::<u32>().ok());
                    let h = std::str::from_utf8(&bytes[after_x..j])
                        .ok()
                        .and_then(|s| s.parse::<u32>().ok());
                    if let (Some(w), Some(h)) = (w, h) {
                        return Some((w, h));
                    }
                }
            }
            continue;
        }
        i += 1;
    }
    None
}

#[cfg(test)]
mod duplicate_finder_tests {
    use super::*;
    use crate::library::model::LibraryFile;

    fn ident(id: i64, title: &str, year: Option<i64>, dur: i64, tmdb: Option<i64>, is_3d: bool) -> LibraryIdentity {
        LibraryIdentity {
            id,
            cheap_fingerprint: format!("fp{id}"),
            strong_fingerprint: None,
            duration_ms: dur,
            tmdb_id: tmdb,
            movie_title: Some(title.to_string()),
            movie_year: year,
            movie_director: None,
            movie_plot: None,
            movie_stars: Vec::new(),
            genres: Vec::new(),
            mpaa_rating: None,
            imdb_id: None,
            imdb_rating: None,
            poster_url: None,
            poster_local_path: None,
            custom_thumbnail_path: None,
            notes: None,
            family_rating: None,
            non_family_friendly: false,
            priority_for_profile: false,
            no_profile_necessary: false,
            is_3d,
            is_extended: false,
            is_documentary: false,
            is_background: false,
            manual_title: false,
            manual_year: false,
            manual_thumbnail: false,
            manual_director: false,
            manual_plot: false,
            first_seen_at: 0,
            last_updated_at: 0,
            maps_filtered_tier: None,
            maps_filtered_summary: None,
            maps_unfiltered_tier: None,
            maps_unfiltered_summary: None,
        }
    }

    fn file(id: i64, path: &str) -> LibraryFile {
        LibraryFile {
            id,
            path: path.to_string(),
            watched_folder_id: 1,
            identity_id: id,
            size_bytes: 0,
            modified_unix: 0,
            resolution: Some(if id % 2 == 0 { "1080p" } else { "720p" }.into()),
            codec: None,
            is_missing: false,
            watch_progress_ms: 0,
            last_watched_at: None,
            watched: false,
            added_at: 0,
            drift_warning: false,
            has_free_sibling: None,
            has_subtitle: None,
            profile_complete: false,
        }
    }

    fn fixture() -> Vec<(LibraryFile, LibraryIdentity)> {
        let rows: &[(&str, &str, Option<i64>, i64, Option<i64>, bool)] = &[
            (r"\\NAS\M\Alien (1979).mkv", "Alien", Some(1979), 7_020_000, Some(348), false),
            (r"\\NAS\M\Alien.1979.Directors.Cut.mkv", "Alien", Some(1979), 6_960_000, None, false),
            (r"\\NAS\M\Aliens (1986).mkv", "Aliens", Some(1986), 8_220_000, Some(679), false),
            (r"\\NAS\M\Mary Poppins 1964.mp4", "Mary Poppins", Some(1964), 8_340_000, None, false),
            (r"\\NAS\M\Mary Poppins Returns 2018.mp4", "Mary Poppins Returns", Some(2018), 7_800_000, None, false),
            (r"\\NAS\M\Mary.Poppins.1964.720p.mkv", "Mary Poppins", Some(1964), 8_320_000, None, false),
            (r"\\NAS\M\The Stand 1994.mkv", "The Stand", Some(1994), 0, None, false),
            (r"\\NAS\M\The Stand 2020.mkv", "The Stand", Some(2020), 0, None, false),
            (r"\\NAS\M\Frozen 3D 2013.mkv", "Frozen", Some(2013), 6_120_000, None, true),
            (r"\\NAS\M\Frozen 2013.mkv", "Frozen", Some(2013), 6_120_000, None, false),
            (r"\\NAS\M\Frozen (2013) 1080p.mkv", "Frozen", Some(2013), 6_130_000, None, false),
            (r"\\NAS\M\Home Video.mp4", "Home Video", None, 0, None, false),
            (r"\\NAS\M\Home Video 2.mp4", "Home Video 2", None, 0, None, false),
            (r"\\NAS\M\Something Else.mkv", "Totally Different", None, 0, Some(348), false),
            (r"\\NAS\M\1917.mkv", "1917", None, 7_140_000, None, false),
            (r"\\NAS\M\1917 (2019).mkv", "1917", Some(2019), 7_150_000, None, false),
        ];
        rows.iter()
            .enumerate()
            .map(|(k, (p, t, y, d, tm, three))| {
                let id = k as i64 + 1;
                (file(id, p), ident(id, t, *y, *d, *tm, *three))
            })
            .collect()
    }

    fn probable(entries: &[(LibraryFile, LibraryIdentity)], i: usize, j: usize) -> bool {
        let (lf, li) = &entries[i];
        let (rf, ri) = &entries[j];
        crate::library::reconcile::score_identity_pair(
            li,
            std::path::Path::new(&lf.path),
            lf.resolution.as_deref(),
            lf.codec.as_deref(),
            ri,
            Some(std::path::Path::new(&rf.path)),
            rf.resolution.as_deref(),
            rf.codec.as_deref(),
            false,
        )
        .band
            == crate::library::reconcile::MatchBand::Probable
    }

    #[test]
    fn probable_pairs_prefilter_matches_full_scan() {
        let entries = fixture();
        let mut old: Vec<(usize, usize)> = Vec::new();
        for i in 0..entries.len() {
            for j in (i + 1)..entries.len() {
                if probable(&entries, i, j) {
                    old.push((i, j));
                }
            }
        }
        let new: Vec<(usize, usize)> = probable_pair_candidates(&entries)
            .into_iter()
            .filter(|&(i, j)| probable(&entries, i, j))
            .collect();
        assert!(!old.is_empty(), "fixture should produce some probable pairs");
        assert_eq!(old, new);
    }

    #[test]
    fn fuzzy_prefilter_matches_full_scan() {
        let entries = fixture();
        let cands: Vec<(i64, String, Option<i64>, bool, bool)> = entries
            .iter()
            .map(|(_, i)| {
                (i.id, fuzzy_title_key(i.movie_title.as_deref().unwrap_or("")), i.movie_year, i.is_3d, i.is_extended)
            })
            .collect();
        let mut old: Vec<(i64, i64, u32)> = Vec::new();
        for i in 0..cands.len() {
            for j in (i + 1)..cands.len() {
                let (a, b) = (&cands[i], &cands[j]);
                if a.1.is_empty() || b.1.is_empty() || a.3 != b.3 || a.4 != b.4 {
                    continue;
                }
                if let (Some(ya), Some(yb)) = (a.2, b.2) {
                    if (ya - yb).abs() > 1 {
                        continue;
                    }
                }
                let s = similarity(&a.1, &b.1);
                if s >= 0.85 {
                    old.push((a.0.min(b.0), a.0.max(b.0), (s * 100.0).round() as u32));
                }
            }
        }
        old.sort();
        let mut new: Vec<(i64, i64, u32)> = fuzzy_dup_pairs(&cands)
            .into_iter()
            .map(|(l, r, s)| (cands[l].0, cands[r].0, (s * 100.0).round() as u32))
            .collect();
        new.sort();
        assert!(!old.is_empty());
        assert_eq!(old, new);
    }
}
