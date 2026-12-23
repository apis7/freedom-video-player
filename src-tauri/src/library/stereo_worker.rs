//! Background 3D detection for the library.
//!
//! Walks identities whose `stereo_layout` is still NULL, one file at a
//! time, and runs the three-layer detector (filename → metadata →
//! picture check). Slow on purpose: one file every few seconds, paused
//! while the player has a file open so it never competes with playback
//! for NAS bandwidth. A ~1200-file library backfills in roughly an hour.

use crate::library::db::LibraryDb;
use crate::playback::stereo::{self, Layout};
use rusqlite::params;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::{Duration, Instant};

const INITIAL_DELAY: Duration = Duration::from_secs(90);
const BETWEEN_FILES: Duration = Duration::from_secs(3);
const IDLE_DELAY: Duration = Duration::from_secs(600);
const PLAYBACK_BACKOFF: Duration = Duration::from_secs(30);

pub fn init(db: LibraryDb) {
    let _ = std::thread::Builder::new()
        .name("library:stereo_worker".into())
        .spawn(move || run(db));
}

/// How long a file that couldn't be read (share offline, file gone,
/// permission error) is skipped before the worker tries it again. The
/// skip set is in memory only, so an app restart retries everything.
const SKIP_RETRY: Duration = Duration::from_secs(6 * 3600);

/// Next (identity, path) still needing detection, skipping paths that
/// failed recently so one unreachable file can't stall every other title.
fn next_candidate(db: &LibraryDb, skipped: &HashMap<String, Instant>) -> Option<(i64, String)> {
    let conn = db.lock();
    let mut stmt = conn
        .prepare(
            "SELECT i.id, f.path
               FROM library_identities i
               JOIN library_files f ON f.identity_id = i.id
              WHERE i.stereo_layout IS NULL AND f.is_missing = 0
              ORDER BY i.id, f.id",
        )
        .ok()?;
    let mut rows = stmt.query([]).ok()?;
    while let Ok(Some(r)) = rows.next() {
        let (Ok(id), Ok(path)) = (r.get::<_, i64>(0), r.get::<_, String>(1)) else { continue };
        match skipped.get(&path) {
            Some(at) if at.elapsed() < SKIP_RETRY => continue,
            _ => return Some((id, path)),
        }
    }
    None
}

/// Persist a detection result for an identity. Sets is_3d=1 for stereo
/// layouts; never clears it (the user may have flagged it by hand).
pub fn store(db: &LibraryDb, identity_id: i64, layout: Layout) {
    let conn = db.lock();
    let _ = conn.execute(
        "UPDATE library_identities SET stereo_layout = ?1 WHERE id = ?2",
        params![layout.as_str(), identity_id],
    );
    if layout.is_3d() {
        let _ = conn.execute(
            "UPDATE library_identities SET is_3d = 1 WHERE id = ?1",
            params![identity_id],
        );
    }
}

fn run(db: LibraryDb) {
    std::thread::sleep(INITIAL_DELAY);
    crate::log!("library:stereo", "worker started");
    let mut skipped: HashMap<String, Instant> = HashMap::new();
    loop {
        if crate::library::orchestrator::PLAYBACK_HOLDS_FILE.load(Ordering::Relaxed) {
            std::thread::sleep(PLAYBACK_BACKOFF);
            continue;
        }
        skipped.retain(|_, at| at.elapsed() < SKIP_RETRY);
        let Some((identity_id, path)) = next_candidate(&db, &skipped) else {
            std::thread::sleep(IDLE_DELAY);
            continue;
        };
        let p = PathBuf::from(&path);
        // Offline share / missing file / no permission: skip this path for
        // a while and move on to the next title (the reachability check is
        // cached per share, so an offline NAS costs one probe, not one per
        // file). Never blocks ~20 s on the SMB timeout.
        if !crate::net_share::reachable(&path) || !p.is_file() {
            crate::log!("library:stereo", "skipping unreadable {path} for {SKIP_RETRY:?}");
            skipped.insert(path, Instant::now());
            std::thread::sleep(BETWEEN_FILES);
            continue;
        }
        let layout = stereo::detect(&p).layout;
        store(&db, identity_id, layout);
        std::thread::sleep(BETWEEN_FILES);
    }
}
