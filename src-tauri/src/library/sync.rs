//! Library Mode — Sync (passive holding-chamber model).
//!
//! Alternate architecture to the live Host/Client model. Each install
//! does ALL the library work locally; periodically writes a copy of
//! its DB to `<home>/library-sync.db`; on launch, checks the sync
//! file's mtime against the local DB and PULLS down if newer.
//!
//! Trade-offs vs Host/Client:
//!   - + No always-on Host required. Single-user, single-device works
//!     the same as Standalone.
//!   - + No lockout overlay; nothing is read-only.
//!   - + Multi-device for the SAME user works as long as you don't
//!     edit two devices simultaneously (last writer wins per-DB).
//!   - − Sync lag — changes propagate every `sync_cadence_minutes`.
//!   - − No row-level merge in V1; whole-DB replacement.
//!     Concurrent edits on the same row → last syncer wins, the
//!     other device's edits are lost. V2 will add row-level merge
//!     by `last_updated_at`.
//!
//! Background tick (`init()`) wakes every minute, checks whether the
//! cadence is due, and EITHER pushes local → sync file OR pulls
//! sync file → local DB. The pull path uses the same restore-marker
//! mechanism the snapshot module uses: it can't hot-swap the live
//! SQLite handle, so it leaves a marker and the change takes effect
//! on next launch. Push is hot — VACUUM INTO works on a live DB.
//!
//! "Newer" = the share file's (mtime, size) differs from what this
//! device recorded right after its own last push / last adoption
//! (`library-sync-stamp.txt` next to library.db). Then this device
//! does NOT push (it would overwrite another desktop's or the Pi
//! gateway's changes); it schedules a pull instead. The marker is
//! consumed BEFORE opening the DB on the next launch (mirrors
//! snapshot's consume_restore_marker behavior).

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, Ordering};
use std::sync::OnceLock;

use tauri::Emitter;

use crate::library::LibraryDb;

const SYNC_LAST_PUSH_AT_KEY: &str = "sync_last_push_at";
const SYNC_LAST_PULL_AT_KEY: &str = "sync_last_pull_at";
const SYNC_CADENCE_MINUTES_KEY: &str = "sync_cadence_minutes";

pub const DEFAULT_CADENCE_MINUTES: i64 = 5;
pub const SYNC_FILE_NAME: &str = "library-sync.db";

static TICK_STARTED: OnceLock<()> = OnceLock::new();
static APP: OnceLock<tauri::AppHandle> = OnceLock::new();

/// `SELECT total_changes()` on the (single, shared) DB connection as of
/// this device's last successful push — or as of launch, before any
/// push. Every write in FVP goes through that one connection, so a
/// higher count now = local changes the share copy doesn't have.
/// -1 = not known yet (treated as "has changes").
static CHANGES_AT_LAST_PUSH: AtomicI64 = AtomicI64::new(-1);
/// The "another device updated the shared library" notice went out.
static CONFLICT_NOTIFIED: AtomicBool = AtomicBool::new(false);

/// Event emitted (once per session) when the share copy was changed by
/// another device AND this device has local changes that won't sync.
pub const CONFLICT_EVENT: &str = "library-sync-conflict";

/// Settings that describe THIS device (its role, its secrets) and must never
/// travel through the shared `library-sync.db`: anyone who can read the share
/// would get the keys, and anyone who can write it could switch a device into
/// Host mode with a key of their choosing (audit 2026-12-23 H3). Clients get
/// the Host key from the home folder's `auth-token` file, not from here.
pub const DEVICE_LOCAL_SETTINGS: &[&str] = &[
    "library_mode",
    "home_folder_path",
    "host_address",
    "host_auth_token",
    "host_readonly_token",
    "client_device_key",
];

fn device_local_in_list() -> String {
    DEVICE_LOCAL_SETTINGS.iter().map(|k| format!("'{k}'")).collect::<Vec<_>>().join(",")
}

/// Remove the device-local settings from a DB file (the copy about to be
/// pushed, or the share copy just adopted).
pub fn strip_device_local_settings(conn: &rusqlite::Connection) -> Result<(), String> {
    conn.execute(
        &format!("DELETE FROM library_settings WHERE key IN ({})", device_local_in_list()),
        [],
    )
    .map(|_| ())
    .map_err(|e| format!("strip device settings: {e}"))
}

/// This device's own values of the device-local settings.
pub fn read_device_local_settings(conn: &rusqlite::Connection) -> Result<Vec<(String, String)>, String> {
    let mut stmt = conn
        .prepare(&format!(
            "SELECT key, value FROM library_settings WHERE key IN ({})",
            device_local_in_list()
        ))
        .map_err(|e| format!("read device settings: {e}"))?;
    let rows = stmt
        .query_map([], |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)))
        .map_err(|e| format!("read device settings: {e}"))?;
    rows.collect::<Result<Vec<_>, _>>().map_err(|e| format!("read device settings: {e}"))
}

/// After adopting a share copy: drop whatever device-local settings it
/// carried and put this device's own back.
pub fn restore_device_local_settings(
    conn: &rusqlite::Connection,
    saved: &[(String, String)],
) -> Result<(), String> {
    strip_device_local_settings(conn)?;
    for (k, v) in saved {
        conn.execute(
            "INSERT OR REPLACE INTO library_settings (key, value) VALUES (?1, ?2)",
            rusqlite::params![k, v],
        )
        .map_err(|e| format!("restore device setting {k}: {e}"))?;
    }
    Ok(())
}

fn total_changes(conn: &rusqlite::Connection) -> i64 {
    conn.query_row("SELECT total_changes()", [], |r| r.get(0))
        .unwrap_or(i64::MAX)
}

/// Local changes since the last successful push (or since launch)?
fn has_unpushed_changes(db: &LibraryDb) -> bool {
    let base = CHANGES_AT_LAST_PUSH.load(Ordering::SeqCst);
    base < 0 || total_changes(&db.lock()) > base
}

/// For the frontend: true once the conflict notice has gone out, so a
/// listener mounted after the event (window reload) still shows it.
pub fn conflict_notified() -> bool {
    CONFLICT_NOTIFIED.load(Ordering::SeqCst)
}

/// Start the once-per-minute tick. Idempotent. Called from setup()
/// after the DB is opened. The tick respects the current mode — it's
/// a no-op when mode != "sync".
pub fn init(app: tauri::AppHandle, db: LibraryDb) {
    if TICK_STARTED.set(()).is_err() {
        return;
    }
    let _ = APP.set(app);
    std::thread::spawn(move || {
        // Baseline for "local changes since the last push": whatever
        // the previous session left unpushed is not counted (a failed
        // close-push is retried by this session's first tick).
        CHANGES_AT_LAST_PUSH.store(total_changes(&db.lock()), Ordering::SeqCst);
        // First check soon after launch so a fresh install pushes
        // its baseline DB to the sync file quickly.
        std::thread::sleep(std::time::Duration::from_secs(45));
        loop {
            match std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| maybe_tick(&db))) {
                Ok(Err(e)) => crate::log!("library:sync", "tick: {e}"),
                Err(_) => crate::log!("library:sync", "ERROR: tick panicked — sync thread continues"),
                Ok(Ok(_)) => {}
            }
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    });
    crate::log!("library:sync", "tick thread started (1-minute check loop)");
}

/// Returns Ok(true) when the tick performed a push or scheduled a
/// pull; Ok(false) when not yet due or mode is irrelevant.
///
/// Fires for BOTH "sync" mode AND "host" mode:
///   - sync mode: push local→mirror, AND pull mirror→local when
///     newer (via restore marker, effective next launch).
///   - host mode: push only. The Host's local DB is authoritative
///     (it accepts live Client writes); pulling from a Sync
///     device's mirror would clobber Client-made edits. Sync
///     devices reading the Host-pushed mirror see the live state;
///     Sync edits made while Host is online may be overwritten
///     when Host pushes next (last-writer-wins; for guaranteed
///     persistence, edits should go through the live Host).
fn maybe_tick(db: &LibraryDb) -> Result<bool, String> {
    let (mode, home, cadence_min) = read_status(db);
    if mode != "sync" && mode != "host" {
        return Ok(false);
    }
    let Some(home_str) = home else {
        return Ok(false);
    };
    let home = std::path::Path::new(&home_str);
    // Fast reachability check first — `is_dir()` on an offline share
    // blocks ~20 s, which stretched the 1-minute tick to ~81 s.
    if !crate::net_share::reachable(&home_str) || !home.is_dir() {
        // Network share unreachable. Don't error noisily; next tick
        // will retry. Log once at debug level.
        crate::log!(
            "library:sync",
            "tick: home folder unreachable, skipping ({home_str})"
        );
        return Ok(false);
    }
    let now = now_unix();
    let last_push = read_setting_i64(db, SYNC_LAST_PUSH_AT_KEY);
    let next_push_due = last_push + (cadence_min * 60);
    let sync_path = home.join(SYNC_FILE_NAME);

    // FRESH-DEVICE GUARD. On Device #2 joining an existing library
    // (picked the share's home folder for the first time), the
    // local DB is empty and the share has Device #1's data. Without
    // this guard the push branch below fires (last_push_at == 0 →
    // due immediately) and VACUUM INTOs the empty local DB right
    // over the share's library-sync.db — annihilating Device #1's
    // series, collections, watch history, etc.
    //
    // Trigger condition is intentionally broad: "local DB has zero
    // library_files rows AND a sync file exists." Catches both the
    // first-tick case AND the recovery case (where Device #2
    // already pushed empty and we want to back out the moment Device
    // #1 pushes real data again). We schedule a pull and return
    // WITHOUT pushing.
    //
    // Edge case: if Device #1's library is also empty, this just
    // schedules a no-op pull each tick — harmless. The first real
    // push only comes after the user has scanned at least one file.
    if mode == "sync"
        && sync_path.is_file()
        && local_db_is_empty(db)
    {
        let sync_size = std::fs::metadata(&sync_path)
            .map(|m| m.len())
            .unwrap_or(0);
        // Don't bother pulling a sync file that's obviously empty too —
        // it's just a baseline scaffold from another fresh device.
        // (~30KB is roughly the minimum SQLite file with FVP's schema.)
        if sync_size > 64 * 1024 {
            crate::log!(
                "library:sync",
                "fresh-device guard: local DB empty + sync file present ({sync_size} bytes) → pull only, push suppressed"
            );
            schedule_pull(db.path(), &sync_path)?;
            set_setting_i64(db, SYNC_LAST_PULL_AT_KEY, now);
            return Ok(true);
        }
    }

    // Did someone else (another desktop, or the GeniusOS gateway on the
    // Pi, which writes library-sync.db while every desktop is closed)
    // write the share copy since this device last pushed or adopted it?
    // If so, pushing would overwrite their changes: adopt theirs instead
    // (restore marker, effective next launch) and push nothing. Checked
    // every tick, push due or not, so a change is noticed within a
    // minute. Compares the share file against the (mtime, size) this
    // device read back from the share file right after its own last
    // push — the same file's own metadata both times, so PC/NAS clock
    // skew doesn't matter.
    let decision = push_decision(db.path(), &sync_path, last_push);
    if let PushDecision::Pull(reason) = decision {
        // Checked BEFORE our own bookkeeping write below.
        let dirty = has_unpushed_changes(db);
        if schedule_pull_once(db.path(), &sync_path)? {
            crate::log!(
                "library:sync",
                "push SUPPRESSED, pull scheduled for next launch: {reason}"
            );
            set_setting_i64(db, SYNC_LAST_PULL_AT_KEY, now);
            if !dirty {
                // That write was ours, not a user change: re-baseline.
                CHANGES_AT_LAST_PUSH.store(total_changes(&db.lock()), Ordering::SeqCst);
            }
        }
        // Nothing local to lose → stay quiet; the pull just happens on
        // next launch. Local changes (now, or made later this session —
        // this runs every tick) → tell the user once.
        if dirty && !CONFLICT_NOTIFIED.swap(true, Ordering::SeqCst) {
            crate::log!(
                "library:sync",
                "CONFLICT: share copy changed by another device and this device has unpushed changes — notifying the user"
            );
            if let Some(app) = APP.get() {
                let _ = app.emit(CONFLICT_EVENT, ());
            }
        }
        return Ok(true);
    }
    if now >= next_push_due {
        push_now(db, &sync_path)?;
        crate::log!(
            "library:sync",
            "push: mode={mode} → mirror written (cadence={cadence_min}min)"
        );
        return Ok(true);
    }
    Ok(false)
}

// ── Share-copy ownership stamp ──────────────────────────────────────
//
// After every push (and after adopting the share copy on launch) this
// device records the share file's (mtime, size) as seen right then, in
// a small file next to library.db. It is per-device state, so it lives
// OUTSIDE the DB (the DB travels between devices with every pull).
// Before any push the share file is stat'ed again: a different stamp
// means another writer replaced it, and this device must not push over
// it. No marker inside the DB is needed, so a writer that knows nothing
// about it (the Pi gateway) is still detected.

/// (mtime, size) of the share copy as stat'ed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShareStamp {
    pub mtime_ns: i128,
    pub size: u64,
}

/// SMB servers may round timestamps; our own push is recognised within
/// this window (another writer would also need the identical size).
const STAMP_MTIME_TOLERANCE_NS: i128 = 2_000_000_000;
/// Before stamps existed (first run after upgrade): the share copy is
/// "someone else's" when its mtime is this much later than this device's
/// recorded last push time (PC clock; generous for PC/NAS skew).
const LEGACY_PUSH_SLOP_SECS: i64 = 120;
/// Roughly the smallest library-sync.db FVP writes for an empty library.
const SCAFFOLD_MAX_BYTES: u64 = 64 * 1024;

impl ShareStamp {
    fn matches(&self, other: &ShareStamp) -> bool {
        self.size == other.size
            && (self.mtime_ns - other.mtime_ns).abs() <= STAMP_MTIME_TOLERANCE_NS
    }
}

pub fn stat_share(p: &Path) -> Option<ShareStamp> {
    let m = std::fs::metadata(p).ok()?;
    if !m.is_file() {
        return None;
    }
    let mt = m.modified().ok()?;
    let mtime_ns = match mt.duration_since(std::time::UNIX_EPOCH) {
        Ok(d) => d.as_nanos() as i128,
        Err(e) => -(e.duration().as_nanos() as i128),
    };
    Some(ShareStamp { mtime_ns, size: m.len() })
}

fn stamp_file(db_path: &Path) -> PathBuf {
    db_path.with_file_name("library-sync-stamp.txt")
}

/// The stamp recorded for `sync_path`, if any (a stamp for a different
/// home folder doesn't count).
pub fn read_stamp(db_path: &Path, sync_path: &Path) -> Option<ShareStamp> {
    let text = std::fs::read_to_string(stamp_file(db_path)).ok()?;
    let mut lines = text.lines();
    let path = lines.next()?;
    if !path.eq_ignore_ascii_case(&sync_path.to_string_lossy()) {
        return None;
    }
    let mtime_ns = lines.next()?.trim().parse().ok()?;
    let size = lines.next()?.trim().parse().ok()?;
    Some(ShareStamp { mtime_ns, size })
}

pub fn write_stamp(db_path: &Path, sync_path: &Path, stamp: ShareStamp) {
    let file = stamp_file(db_path);
    let tmp = file.with_extension("txt.tmp");
    let body = format!(
        "{}\n{}\n{}\n",
        sync_path.to_string_lossy(),
        stamp.mtime_ns,
        stamp.size
    );
    let res = std::fs::write(&tmp, body).and_then(|_| std::fs::rename(&tmp, &file));
    if let Err(e) = res {
        let _ = std::fs::remove_file(&tmp);
        crate::log!("library:sync", "write share stamp FAILED: {e}");
    }
}

/// Record the share copy as "in step with this device" right now.
fn record_share_stamp(db_path: &Path, sync_path: &Path) {
    match stat_share(sync_path) {
        Some(s) => write_stamp(db_path, sync_path, s),
        None => crate::log!("library:sync", "stamp: could not stat {} after push", sync_path.display()),
    }
}

#[derive(Debug, PartialEq, Eq)]
pub enum PushDecision {
    Push,
    Pull(String),
}

/// May this device push over the share copy? Pure, for tests.
pub fn decide_push(
    recorded: Option<ShareStamp>,
    share: Option<ShareStamp>,
    last_push_at: i64,
) -> PushDecision {
    let Some(share) = share else {
        return PushDecision::Push; // nothing there to overwrite
    };
    match recorded {
        Some(rec) if rec.matches(&share) => PushDecision::Push,
        Some(rec) => PushDecision::Pull(format!(
            "share copy changed since this device last pushed/adopted it (recorded size={} mtime_ns={}, now size={} mtime_ns={})",
            rec.size, rec.mtime_ns, share.size, share.mtime_ns
        )),
        None if last_push_at <= 0 => {
            if share.size <= SCAFFOLD_MAX_BYTES {
                // Only an empty scaffold from another fresh device.
                PushDecision::Push
            } else {
                PushDecision::Pull(format!(
                    "this device has never pushed and a share copy exists ({} bytes) — adopting it first",
                    share.size
                ))
            }
        }
        None => {
            // First run after the stamp was introduced.
            let share_secs = (share.mtime_ns / 1_000_000_000) as i64;
            if share_secs > last_push_at + LEGACY_PUSH_SLOP_SECS {
                PushDecision::Pull(format!(
                    "no stamp yet; share copy (mtime {share_secs}) is newer than this device's last push ({last_push_at})"
                ))
            } else {
                PushDecision::Push
            }
        }
    }
}

fn push_decision(db_path: &Path, sync_path: &Path, last_push_at: i64) -> PushDecision {
    if force_push_file(db_path).exists() {
        // The user restored a snapshot: their choice wins over the share copy.
        return PushDecision::Push;
    }
    decide_push(read_stamp(db_path, sync_path), stat_share(sync_path), last_push_at)
}

fn force_push_file(db_path: &Path) -> PathBuf {
    db_path.with_file_name("library-sync-force-push")
}

/// Called after the user restored a SNAPSHOT (not the share copy): the
/// next push may overwrite the share copy even though it isn't ours,
/// otherwise the next tick would see "share changed" and pull the share
/// copy back over the restore. Cleared by the next successful push.
pub fn note_local_restore(db_path: &Path) {
    if let Err(e) = std::fs::write(force_push_file(db_path), b"1") {
        crate::log!("library:sync", "write force-push marker FAILED: {e}");
    }
}

/// Called by the restore path after the share copy has been adopted as
/// the local DB: from now on that copy counts as "ours".
pub fn note_adopted_share_copy(db_path: &Path, sync_path: &Path, stamp: ShareStamp) {
    write_stamp(db_path, sync_path, stamp);
    let _ = std::fs::remove_file(force_push_file(db_path));
}

/// Write a fresh copy of the local DB to the sync file. Uses
/// VACUUM INTO for the same reasons the snapshot module does:
/// atomic-from-source-perspective and produces a clean (defragged)
/// copy. Writes to a `.tmp` then renames to be crash-safe.
pub fn push_now(db: &LibraryDb, sync_path: &Path) -> Result<(), String> {
    if let Some(parent) = sync_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| format!("create parent: {e}"))?;
    }
    let started = std::time::Instant::now();
    // VACUUM INTO a LOCAL temp file, so the global DB lock is held only
    // for a fast local write — never for the duration of an SMB write
    // (which blocked every UI command and scan step).
    let local = std::env::temp_dir().join(format!("fvp_sync_push_{}.db", std::process::id()));
    // VACUUM INTO refuses to write over an existing file.
    let _ = std::fs::remove_file(&local);
    let changes_in_copy = {
        let conn = db.lock();
        // Recorded inside the pushed copy, and before the change count is
        // taken, so this bookkeeping write doesn't read as a user edit.
        let _ = crate::library::db::set_setting(
            &conn,
            SYNC_LAST_PUSH_AT_KEY,
            &now_unix().to_string(),
        );
        let n = total_changes(&conn);
        conn.execute(
            &format!(
                "VACUUM INTO '{}'",
                local.to_string_lossy().replace('\'', "''")
            ),
            [],
        )
        .map_err(|e| format!("VACUUM INTO {}: {e}", local.display()))?;
        n
    };
    // Copy to the share under a temp name, then rename over the real
    // file. A leftover `.tmp` from an interrupted push (crash, SMB drop)
    // used to make every later push fail with "output file already
    // exists" — clear it first, and clean up if this push fails.
    // The share copy never carries this device's role or keys.
    let stripped = rusqlite::Connection::open(&local)
        .map_err(|e| format!("open push copy: {e}"))
        .and_then(|c| strip_device_local_settings(&c));
    if let Err(e) = stripped {
        let _ = std::fs::remove_file(&local);
        return Err(e);
    }
    let tmp = sync_path.with_extension("db.tmp");
    let _ = std::fs::remove_file(&tmp);
    let copied = std::fs::copy(&local, &tmp)
        .map_err(|e| format!("copy {} → {}: {e}", local.display(), tmp.display()));
    let _ = std::fs::remove_file(&local);
    if let Err(e) = copied {
        let _ = std::fs::remove_file(&tmp);
        return Err(e);
    }
    // If the destination exists already (previous sync), rename
    // overwrites on Windows for files (atomically).
    if let Err(e) = std::fs::rename(&tmp, sync_path) {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("rename {} → {}: {e}", tmp.display(), sync_path.display()));
    }
    // What the share copy looks like right after OUR write — the next
    // push checks it is still exactly this before overwriting.
    record_share_stamp(db.path(), sync_path);
    CHANGES_AT_LAST_PUSH.store(changes_in_copy, Ordering::SeqCst);
    let _ = std::fs::remove_file(force_push_file(db.path()));
    crate::log!(
        "library:sync",
        "push: wrote {} in {:?} ({} bytes)",
        sync_path.display(),
        started.elapsed(),
        std::fs::metadata(sync_path).map(|m| m.len()).unwrap_or(0)
    );
    Ok(())
}

/// "Local DB has no library_files rows" — drives the fresh-device
/// pull-only guard. Cheap: indexed COUNT(*) on a single table.
fn local_db_is_empty(db: &LibraryDb) -> bool {
    let conn = db.lock();
    let n: i64 = conn
        .query_row("SELECT COUNT(*) FROM library_files", [], |r| r.get(0))
        .unwrap_or(0);
    n == 0
}

/// Force a sync PULL regardless of cadence or mtime comparison.
/// UI-triggered recovery for Device #2-clobbered-share scenarios
/// where the user wants to forcibly drop local state and re-pull
/// from the share. Schedules a restore marker; the change takes
/// effect on next launch.
pub fn force_pull(db: &LibraryDb) -> Result<PathBuf, String> {
    let home = home_folder(db).ok_or_else(|| {
        "No home folder set. Pick one in Settings → Library before pulling.".to_string()
    })?;
    if !home.is_dir() {
        return Err(format!(
            "Home folder not reachable right now: {}",
            home.display()
        ));
    }
    let sync_path = home.join(SYNC_FILE_NAME);
    if !sync_path.is_file() {
        return Err(format!(
            "No sync file at {} — nothing to pull. The Host or other Sync device hasn't written one yet.",
            sync_path.display()
        ));
    }
    schedule_pull(db.path(), &sync_path)?;
    set_setting_i64(db, SYNC_LAST_PULL_AT_KEY, now_unix());
    Ok(sync_path)
}

/// Force a sync push regardless of cadence. UI-triggered, and the
/// close-time push. Never pushes in Client mode (the local DB is only a
/// cache of the Host's) or over a share copy someone else wrote since
/// this device last pushed it (a pull is scheduled instead).
pub fn force_push(db: &LibraryDb) -> Result<PathBuf, String> {
    let t0 = std::time::Instant::now();
    let (mode, home, last_push) = status_or_busy(db)?;
    crate::log!("library:sync", "force_push: settings read in {:?}", t0.elapsed());
    if mode == "client" {
        return Err(
            "Client mode: this install's library is a cache of the Host's, so it is never pushed to the home folder."
                .to_string(),
        );
    }
    let home = home.ok_or_else(|| {
        "No home folder set. Pick one in Settings → Library before syncing.".to_string()
    })?;
    // Quick (1.5 s) probe first: `is_dir` on an offline share waits out
    // the SMB timeout (~20 s+).
    let online = crate::net_share::reachable(&home.to_string_lossy());
    crate::log!("library:sync", "force_push: share probe {} after {:?}", if online { "answered" } else { "failed" }, t0.elapsed());
    if !online || !home.is_dir() {
        return Err(format!(
            "Home folder not reachable right now: {}",
            home.display()
        ));
    }
    let sync_path = home.join(SYNC_FILE_NAME);
    if let PushDecision::Pull(reason) = push_decision(db.path(), &sync_path, last_push) {
        let _ = schedule_pull_once(db.path(), &sync_path);
        crate::log!("library:sync", "force_push: SUPPRESSED, pull scheduled: {reason}");
        return Err(format!(
            "Not pushed: the library copy in the home folder was changed by another device. It will be adopted on the next launch (your current library is backed up first). ({reason})"
        ));
    }
    push_now(db, &sync_path)?;
    Ok(sync_path)
}

/// Write the restore marker so the next boot pulls this sync file
/// down. Same mechanism as snapshot::schedule_restore.
fn schedule_pull(db_path: &Path, sync_path: &Path) -> Result<(), String> {
    let marker = db_path.with_file_name("library-restore-from");
    std::fs::write(&marker, sync_path.to_string_lossy().as_bytes())
        .map_err(|e| format!("write pull marker: {e}"))?;
    crate::log!(
        "library:sync",
        "schedule_pull: marker at {} → {}",
        marker.display(),
        sync_path.display()
    );
    Ok(())
}

/// `schedule_pull` unless the same pull is already pending. Ok(true)
/// when the marker was newly written.
fn schedule_pull_once(db_path: &Path, sync_path: &Path) -> Result<bool, String> {
    let marker = db_path.with_file_name("library-restore-from");
    if let Ok(existing) = std::fs::read_to_string(&marker) {
        if existing.trim() == sync_path.to_string_lossy() {
            return Ok(false);
        }
        // A snapshot restore the user asked for is pending — don't
        // replace it with a pull.
        if !existing.trim().is_empty() {
            return Ok(false);
        }
    }
    schedule_pull(db_path, sync_path)?;
    Ok(true)
}

fn home_folder(db: &LibraryDb) -> Option<PathBuf> {
    let conn = db.lock();
    crate::library::db::get_setting(&conn, "home_folder_path")
        .ok()
        .flatten()
        .map(PathBuf::from)
}

/// (mode, home folder, last push time) for the close path: gives up
/// (and names the lock holder in the log) rather than wait on a thread
/// stuck on the NAS.
fn status_or_busy(db: &LibraryDb) -> Result<(String, Option<PathBuf>, i64), String> {
    let Some(conn) = db.try_lock_for(std::time::Duration::from_millis(1500)) else {
        let holder = crate::library::db::last_lock_holder();
        crate::log!("library:sync", "force_push: DB busy, held by {holder}");
        return Err(format!("Library database busy (held by {holder})"));
    };
    let get = |k: &str| crate::library::db::get_setting(&conn, k).ok().flatten();
    let mode = get("library_mode").unwrap_or_else(|| "standalone".to_string());
    let home = get("home_folder_path").map(PathBuf::from);
    let last_push = get(SYNC_LAST_PUSH_AT_KEY)
        .and_then(|s| s.parse().ok())
        .unwrap_or(0);
    Ok((mode, home, last_push))
}

fn read_status(db: &LibraryDb) -> (String, Option<String>, i64) {
    let conn = db.lock();
    let mode = crate::library::db::get_setting(&conn, "library_mode")
        .ok()
        .flatten()
        .unwrap_or_else(|| "standalone".to_string());
    let home = crate::library::db::get_setting(&conn, "home_folder_path")
        .ok()
        .flatten();
    let cadence = crate::library::db::get_setting(&conn, SYNC_CADENCE_MINUTES_KEY)
        .ok()
        .flatten()
        .and_then(|s| s.parse().ok())
        .unwrap_or(DEFAULT_CADENCE_MINUTES)
        .clamp(1, 1440);
    (mode, home, cadence)
}

fn read_setting_i64(db: &LibraryDb, key: &str) -> i64 {
    let conn = db.lock();
    crate::library::db::get_setting(&conn, key)
        .ok()
        .flatten()
        .and_then(|s| s.parse().ok())
        .unwrap_or(0)
}

fn set_setting_i64(db: &LibraryDb, key: &str, value: i64) {
    let conn = db.lock();
    let _ = crate::library::db::set_setting(&conn, key, &value.to_string());
}

pub fn set_cadence_minutes(db: &LibraryDb, minutes: i64) -> Result<(), String> {
    let n = minutes.clamp(1, 1440);
    let conn = db.lock();
    crate::library::db::set_setting(&conn, SYNC_CADENCE_MINUTES_KEY, &n.to_string())
}

fn mtime_unix(p: &Path) -> i64 {
    p.metadata()
        .and_then(|m| m.modified())
        .ok()
        .and_then(|t| t.duration_since(std::time::UNIX_EPOCH).ok())
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

#[derive(Debug, serde::Serialize)]
pub struct SyncStatus {
    pub mode_is_sync: bool,
    pub home_folder_path: Option<String>,
    pub sync_file_path: Option<String>,
    pub sync_file_exists: bool,
    pub sync_file_mtime: i64,
    pub sync_file_size_bytes: u64,
    pub local_db_mtime: i64,
    pub last_push_at: i64,
    pub last_pull_at: i64,
    pub cadence_minutes: i64,
}

pub fn read_full_status(db: &LibraryDb) -> SyncStatus {
    let (mode, home, cadence_minutes) = read_status(db);
    let home_pb = home.as_deref().map(PathBuf::from);
    let sync_path = home_pb.as_ref().map(|h| h.join(SYNC_FILE_NAME));
    let (exists, mtime, size) = match &sync_path {
        Some(p) if p.is_file() => (
            true,
            mtime_unix(p),
            std::fs::metadata(p).map(|m| m.len()).unwrap_or(0),
        ),
        _ => (false, 0, 0),
    };
    SyncStatus {
        mode_is_sync: mode == "sync",
        home_folder_path: home,
        sync_file_path: sync_path.map(|p| p.to_string_lossy().into_owned()),
        sync_file_exists: exists,
        sync_file_mtime: mtime,
        sync_file_size_bytes: size,
        local_db_mtime: mtime_unix(db.path()),
        last_push_at: read_setting_i64(db, SYNC_LAST_PUSH_AT_KEY),
        last_pull_at: read_setting_i64(db, SYNC_LAST_PULL_AT_KEY),
        cadence_minutes,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn st(secs: i64, size: u64) -> ShareStamp {
        ShareStamp { mtime_ns: secs as i128 * 1_000_000_000, size }
    }

    #[test]
    fn push_when_share_matches_own_last_push() {
        let s = st(1_000, 500_000);
        assert_eq!(decide_push(Some(s), Some(s), 990), PushDecision::Push);
        // SMB timestamp rounding within tolerance still counts as ours.
        assert_eq!(decide_push(Some(s), Some(st(1_001, 500_000)), 990), PushDecision::Push);
    }

    #[test]
    fn pull_when_someone_else_wrote_share() {
        let ours = st(1_000, 500_000);
        // Pi rewrote it 9 minutes later, same page count (same size).
        assert!(matches!(
            decide_push(Some(ours), Some(st(1_540, 500_000)), 990),
            PushDecision::Pull(_)
        ));
        // Another desktop pushed a different size at the same second.
        assert!(matches!(
            decide_push(Some(ours), Some(st(1_000, 512_000)), 990),
            PushDecision::Pull(_)
        ));
    }

    #[test]
    fn push_when_no_share_copy() {
        assert_eq!(decide_push(None, None, 0), PushDecision::Push);
        assert_eq!(decide_push(Some(st(1, 1)), None, 5), PushDecision::Push);
    }

    #[test]
    fn joining_device_pulls_first() {
        assert!(matches!(
            decide_push(None, Some(st(1_000, 900_000)), 0),
            PushDecision::Pull(_)
        ));
        // An empty scaffold from another fresh device is not worth adopting.
        assert_eq!(decide_push(None, Some(st(1_000, 40_000)), 0), PushDecision::Push);
    }

    #[test]
    fn upgrade_without_stamp_uses_last_push_time() {
        // Share written by us at close (mtime just before last_push_at).
        assert_eq!(decide_push(None, Some(st(995, 900_000)), 1_000), PushDecision::Push);
        // Share written by the Pi long after our last push.
        assert!(matches!(
            decide_push(None, Some(st(1_000 + 600, 900_000)), 1_000),
            PushDecision::Pull(_)
        ));
    }

    #[test]
    fn stamp_roundtrip_is_keyed_by_share_path() {
        let dir = std::env::temp_dir().join(format!("fvp_stamp_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let db = dir.join("library.db");
        let share = PathBuf::from(r"\NAS\Jay_Movies\library-sync.db");
        let s = ShareStamp { mtime_ns: 1_234_567_890_123, size: 77 };
        write_stamp(&db, &share, s);
        assert_eq!(read_stamp(&db, &share), Some(s));
        assert_eq!(read_stamp(&db, Path::new(r"\NAS\Other\library-sync.db")), None);
        let _ = std::fs::remove_dir_all(&dir);
    }
}

#[cfg(test)]
mod device_local_settings_tests {
    use super::*;

    fn db_with(rows: &[(&str, &str)]) -> rusqlite::Connection {
        let c = rusqlite::Connection::open_in_memory().unwrap();
        c.execute_batch("CREATE TABLE library_settings (key TEXT PRIMARY KEY, value TEXT NOT NULL);").unwrap();
        for (k, v) in rows {
            c.execute("INSERT INTO library_settings VALUES (?1, ?2)", rusqlite::params![k, v]).unwrap();
        }
        c
    }

    fn get(c: &rusqlite::Connection, k: &str) -> Option<String> {
        c.query_row("SELECT value FROM library_settings WHERE key = ?1", [k], |r| r.get(0)).ok()
    }

    // Regression (audit 2026-12-23 H3): the shared copy carries no device
    // role/keys, and adopting it keeps this device's own.
    #[test]
    fn push_copy_has_no_device_keys() {
        let c = db_with(&[("host_auth_token", "secret"), ("host_readonly_token", "ro"), ("library_mode", "host"), ("clock_format", "24h")]);
        strip_device_local_settings(&c).unwrap();
        assert_eq!(get(&c, "host_auth_token"), None);
        assert_eq!(get(&c, "host_readonly_token"), None);
        assert_eq!(get(&c, "library_mode"), None);
        assert_eq!(get(&c, "clock_format").as_deref(), Some("24h"));
    }

    #[test]
    fn adopted_copy_keeps_this_devices_role() {
        let mine = db_with(&[("library_mode", "client"), ("home_folder_path", r"\\NAS\x")]);
        let saved = read_device_local_settings(&mine).unwrap();
        // A tampered share copy tries to turn this device into an open Host.
        let adopted = db_with(&[("library_mode", "host"), ("host_auth_token", ""), ("clock_format", "12h")]);
        restore_device_local_settings(&adopted, &saved).unwrap();
        assert_eq!(get(&adopted, "library_mode").as_deref(), Some("client"));
        assert_eq!(get(&adopted, "host_auth_token"), None);
        assert_eq!(get(&adopted, "home_folder_path").as_deref(), Some(r"\\NAS\x"));
        assert_eq!(get(&adopted, "clock_format").as_deref(), Some("12h"));
    }
}
