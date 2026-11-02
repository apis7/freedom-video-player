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
use std::path::PathBuf;
use std::sync::atomic::Ordering;
use std::time::Duration;

const INITIAL_DELAY: Duration = Duration::from_secs(90);
const BETWEEN_FILES: Duration = Duration::from_secs(3);
const IDLE_DELAY: Duration = Duration::from_secs(600);
const PLAYBACK_BACKOFF: Duration = Duration::from_secs(30);

pub fn init(db: LibraryDb) {
    let _ = std::thread::Builder::new()
        .name("library:stereo_worker".into())
        .spawn(move || run(db));
}

fn next_candidate(db: &LibraryDb) -> Option<(i64, String)> {
    let conn = db.lock();
    conn.query_row(
        "SELECT i.id, f.path
           FROM library_identities i
           JOIN library_files f ON f.identity_id = i.id
          WHERE i.stereo_layout IS NULL AND f.is_missing = 0
          ORDER BY i.id
          LIMIT 1",
        [],
        |r| Ok((r.get(0)?, r.get(1)?)),
    )
    .ok()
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
    loop {
        if crate::library::orchestrator::PLAYBACK_HOLDS_FILE.load(Ordering::Relaxed) {
            std::thread::sleep(PLAYBACK_BACKOFF);
            continue;
        }
        let Some((identity_id, path)) = next_candidate(&db) else {
            std::thread::sleep(IDLE_DELAY);
            continue;
        };
        let p = PathBuf::from(&path);
        // Offline share: don't block ~20 s on the SMB timeout, back off.
        if !crate::net_share::reachable(&path) {
            std::thread::sleep(IDLE_DELAY);
            continue;
        }
        let layout = if p.is_file() {
            stereo::detect(&p).layout
        } else {
            // Unreachable right now (NAS offline?) — leave NULL and back
            // off so we retry later instead of spinning.
            std::thread::sleep(IDLE_DELAY);
            continue;
        };
        store(&db, identity_id, layout);
        std::thread::sleep(BETWEEN_FILES);
    }
}
