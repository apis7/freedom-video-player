//! Per-folder mtime signature cache.
//!
//! When the scanner re-walks a watched folder, the goal is to do as
//! little I/O as possible for subtrees whose contents are unchanged.
//! On a SMB share with 1100 files spread over 540 directories, a
//! no-op rescan of the OLD scheme cost roughly ~10 seconds (4.9 s of
//! readdir + 4 s of per-file stat). With the signature cache, the
//! same scan reduces to ~540 directory mtime stats + a handful of
//! bulk UPDATEs.
//!
//! Algorithm sketch (see `smart_enumerate`):
//!
//!   For each directory D the walker visits:
//!     1. stat(D) → current mtime
//!     2. If signature[D] exists AND (cached_mtime, cached_count)
//!        matches (current_mtime, current_count):
//!          - mark D as CLEAN
//!          - DO NOT re-stat each file under D — they are unchanged
//!            (a file rename / add / delete would have bumped D's
//!            mtime)
//!          - still recurse into D's subdirs, because a deeper edit
//!            does NOT necessarily bump D's mtime
//!     3. Else:
//!          - readdir(D), record video files as dirty, recurse into
//!            subdirs
//!          - stage an updated signature for D
//!
//! After the walk, `run_scan_folder` does ONE bulk UPDATE clearing
//! `is_missing` for every library_files row whose parent dir is in
//! the CLEAN set, then runs the existing per-file index_file flow
//! only for the dirty files.
//!
//! Edge cases the cache deliberately ignores:
//!   - Some SMB servers do not bump a directory's mtime when a file
//!     INSIDE it changes size (only when a child entry is added /
//!     removed / renamed). The `child_count` part of the signature is
//!     still 100% correct for those — but the file's own size/mtime
//!     can drift silently. We accept this: index_file's content
//!     fingerprint isn't relied on for the no-op-rescan path, only
//!     for new identities. A user who edits in place will see the
//!     identity stay stale until the file's modified_unix touches
//!     trigger a real re-fingerprint, which they can force via the
//!     Rescan button.
//!   - Clock skew: if the NAS clock drifts backwards, an old
//!     signature's mtime may look "newer" than the current one. The
//!     cache treats any mismatch (newer or older) as dirty, so we
//!     fall back to a full enumeration. No data loss, just a slow
//!     scan once.

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use rusqlite::params;

use crate::library::db::LibraryDb;

/// One cached folder signature, read from / written back to the
/// `folder_signatures` table.
///
/// **Why a name-hash, not mtime?** Earlier iterations of this module
/// keyed the cache off the directory's mtime. That meant one extra
/// `std::fs::metadata(dir)` round-trip per directory, in addition to
/// the readdir() the walker already needed. On a healthy local disk
/// that's free. On a flaky SMB share it doubled the round-trips and
/// could cascade into multi-second timeouts that wedged the whole
/// scan (and the UI process behind it). The hash form below is
/// computed entirely from the readdir() the walker already does — no
/// extra SMB ops, ever. We still store the field under the column
/// name `mtime_unix` in the schema (no migration needed) because the
/// shape is the same i64.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirSignature {
    /// Order-independent hash of the names of the directory's
    /// immediate children. Detects adds, removes, and renames — any
    /// edit that changes the entry list bumps this. In-place content
    /// edits (same name, different bytes) deliberately do NOT bump
    /// it; index_file's per-file size+mtime check catches those when
    /// the file is re-stat'd, and we tolerate the case where a
    /// "clean" dir contains a file whose content silently changed
    /// (a rescan with the Rescan button always re-verifies).
    pub mtime_unix: i64,
    pub child_count: i64,
}

/// Result of walking a watched folder against a signature cache.
pub struct SmartScanResult {
    /// Absolute paths of video files in directories whose signature
    /// did NOT match (or for which no signature existed). These get
    /// the full index_file treatment.
    pub dirty_files: Vec<PathBuf>,
    /// Absolute paths of directories whose signature DID match. The
    /// caller uses these to bulk-clear is_missing for files under
    /// each one (no readdir, no per-file stat).
    pub clean_dirs: Vec<PathBuf>,
    /// Absolute paths of directories whose signature changed (or
    /// didn't exist). The caller's free-sibling / MAPS refresh pass
    /// can scope itself to just these — no need to re-scan parent
    /// directories that didn't change.
    pub dirty_dirs: Vec<PathBuf>,
    /// Directories the walk could not list (SMB hiccup, permissions).
    /// Their contents are UNKNOWN, not gone — the caller must not flag
    /// the files under them as missing.
    pub unreadable_dirs: Vec<PathBuf>,
    /// New signatures to write back to the DB, keyed by relative
    /// path (forward-slash normalised, empty string = root).
    pub new_signatures: HashMap<String, DirSignature>,
}

/// Load every cached signature for one watched folder into memory.
/// Returned map is keyed by `rel_path` (the same key the table uses).
pub fn load_signatures(db: &LibraryDb, folder_id: i64) -> HashMap<String, DirSignature> {
    let conn = db.lock();
    let mut stmt = match conn.prepare(
        "SELECT rel_path, mtime_unix, child_count FROM folder_signatures WHERE watched_folder_id = ?1",
    ) {
        Ok(s) => s,
        Err(_) => return HashMap::new(),
    };
    let mut out = HashMap::new();
    let rows = stmt.query_map(params![folder_id], |r| {
        Ok((
            r.get::<_, String>(0)?,
            DirSignature {
                mtime_unix: r.get::<_, i64>(1)?,
                child_count: r.get::<_, i64>(2)?,
            },
        ))
    });
    if let Ok(it) = rows {
        for row in it.flatten() {
            out.insert(row.0, row.1);
        }
    }
    out
}

/// Replace this folder's signature rows with the given map. Done in a
/// single transaction so a crash mid-write leaves the prior cache
/// intact rather than a partially-updated mix.
pub fn save_signatures(
    db: &LibraryDb,
    folder_id: i64,
    signatures: &HashMap<String, DirSignature>,
) -> Result<(), String> {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let mut conn = db.lock();
    let tx = conn
        .transaction()
        .map_err(|e| format!("folder_sig tx: {e}"))?;
    tx.execute(
        "DELETE FROM folder_signatures WHERE watched_folder_id = ?1",
        params![folder_id],
    )
    .map_err(|e| format!("clear sigs: {e}"))?;
    {
        let mut stmt = tx
            .prepare(
                "INSERT INTO folder_signatures (watched_folder_id, rel_path, mtime_unix, child_count, last_scanned_at)
                 VALUES (?1, ?2, ?3, ?4, ?5)",
            )
            .map_err(|e| format!("prepare insert sig: {e}"))?;
        for (rel, sig) in signatures {
            stmt.execute(params![folder_id, rel, sig.mtime_unix, sig.child_count, now])
                .map_err(|e| format!("insert sig: {e}"))?;
        }
    }
    tx.commit().map_err(|e| format!("commit sigs: {e}"))?;
    Ok(())
}

/// Normalise a relative path to the forward-slash form used as the
/// cache key. Empty string means "the root itself".
pub fn rel_key(root: &Path, dir: &Path) -> String {
    match dir.strip_prefix(root) {
        Ok(stripped) => stripped.to_string_lossy().replace('\\', "/"),
        Err(_) => String::new(),
    }
}

/// Walk `root` against `signatures` and classify each directory as
/// CLEAN (matched cache) or DIRTY (no cache or mismatch). Only DIRTY
/// directories have their contents enumerated — CLEAN directories are
/// trusted to contain the same file set as last scan, so the caller
/// can bulk-clear is_missing for files under them without doing a
/// single per-file stat.
///
/// `max_depth` matches `enumerate_videos`'s semantics — depths beyond
/// it are not visited at all. `recursive=false` is modelled as
/// max_depth=1 by the caller.
pub fn smart_enumerate(
    root: &Path,
    max_depth: usize,
    signatures: &HashMap<String, DirSignature>,
) -> SmartScanResult {
    let mut result = SmartScanResult {
        dirty_files: Vec::new(),
        clean_dirs: Vec::new(),
        dirty_dirs: Vec::new(),
        unreadable_dirs: Vec::new(),
        new_signatures: HashMap::new(),
    };
    // Breadth-first, one level at a time. The slow part of a scan is the
    // directory listing itself (~12 ms per SMB round trip; 653 dirs took
    // ~8 s one after another), so each level's directories are listed by
    // a few threads at once. Everything else stays sequential.
    let mut frontier: Vec<PathBuf> = vec![root.to_path_buf()];
    let mut depth = 0usize;
    while !frontier.is_empty() && depth < max_depth {
        let listed = list_dirs_parallel(&frontier);
        let mut next: Vec<PathBuf> = Vec::new();
        for (dir, entries) in frontier.iter().zip(listed) {
            process_dir(root, dir, entries, signatures, &mut result, &mut next);
        }
        frontier = next;
        depth += 1;
    }
    result
}

/// `read_dir_entries` for many directories at once. Results line up with
/// `dirs`; `None` = that directory could not be listed.
fn list_dirs_parallel(dirs: &[PathBuf]) -> Vec<Option<Vec<LightEntry>>> {
    const WORKERS: usize = 8;
    if dirs.len() < 2 {
        return dirs.iter().map(|d| read_dir_entries(d)).collect();
    }
    let cursor = std::sync::atomic::AtomicUsize::new(0);
    let slots: Vec<parking_lot::Mutex<Option<Vec<LightEntry>>>> =
        dirs.iter().map(|_| parking_lot::Mutex::new(None)).collect();
    std::thread::scope(|s| {
        for _ in 0..WORKERS.min(dirs.len()) {
            s.spawn(|| loop {
                let i = cursor.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                if i >= dirs.len() {
                    break;
                }
                *slots[i].lock() = read_dir_entries(&dirs[i]);
            });
        }
    });
    slots.into_iter().map(|m| m.into_inner()).collect()
}

fn process_dir(
    root: &Path,
    dir: &Path,
    listed: Option<Vec<LightEntry>>,
    signatures: &HashMap<String, DirSignature>,
    out: &mut SmartScanResult,
    next: &mut Vec<PathBuf>,
) {
    // ONE readdir() per directory. NO separate metadata() call — that
    // was the SMB-timeout cascade that wedged the v12 first deploy.
    // Everything we need (entry names, types, hashable identity) is
    // already in the find-struct that readdir returns.
    let entries = match listed {
        Some(e) => e,
        None => {
            out.unreadable_dirs.push(dir.to_path_buf());
            return;
        }
    };
    let cur_hash = name_hash(&entries);
    let cur_child_count = entries.len() as i64;

    let key = rel_key(root, dir);
    let cached = signatures.get(&key);
    let is_clean = matches!(
        cached,
        Some(s) if s.mtime_unix == cur_hash && s.child_count == cur_child_count
    );

    // Stage the (possibly updated) signature. CLEAN dirs re-stage the
    // same numbers so the row's last_scanned_at advances — useful for
    // diagnosing "when did this dir last verify?".
    out.new_signatures.insert(
        key.clone(),
        DirSignature {
            mtime_unix: cur_hash,
            child_count: cur_child_count,
        },
    );

    if is_clean {
        out.clean_dirs.push(dir.to_path_buf());
    } else {
        out.dirty_dirs.push(dir.to_path_buf());
        // Dirty: file set in this dir may differ from last scan, so
        // we need to enumerate.
        for entry in &entries {
            if entry.is_dir {
                // skip recycle bins / code folders, same as the old walker
                if is_recycle_bin_name(&entry.name)
                    || crate::library::index::is_skipped_dir_name(&entry.name)
                {
                    continue;
                }
            } else if let Some(ext) = entry.extension.as_deref() {
                let p = dir.join(&entry.name);
                if crate::library::index::is_video_extension(ext)
                    && crate::library::index::passes_content_check(&p)
                {
                    out.dirty_files.push(p);
                }
            }
        }
    }

    // Recurse into subdirs in BOTH the clean + dirty cases. A clean
    // parent does not guarantee clean children — a file edited two
    // levels down does NOT bump its grandparent's entry list (its
    // PARENT's, yes; the grandparent's, no).
    for entry in entries {
        if !entry.is_dir
            || is_recycle_bin_name(&entry.name)
            || crate::library::index::is_skipped_dir_name(&entry.name)
        {
            continue;
        }
        next.push(dir.join(&entry.name));
    }
}

struct LightEntry {
    name: String,
    is_dir: bool,
    extension: Option<String>,
}

fn read_dir_entries(dir: &Path) -> Option<Vec<LightEntry>> {
    let it = std::fs::read_dir(dir).ok()?;
    let mut entries = Vec::new();
    for raw in it.flatten() {
        let path = raw.path();
        let name = match path.file_name().and_then(|s| s.to_str()) {
            Some(s) => s.to_string(),
            None => continue,
        };
        let is_dir = raw
            .file_type()
            .map(|t| t.is_dir())
            .unwrap_or_else(|_| path.is_dir());
        let extension = path
            .extension()
            .and_then(|e| e.to_str())
            .map(|s| s.to_string());
        entries.push(LightEntry {
            name,
            is_dir,
            extension,
        });
    }
    Some(entries)
}

/// Order-independent FNV-1a XOR-fold over the entry names. Catches
/// adds, removes, renames; deliberately does not depend on file size
/// or content (those are checked per-file by index_file when the dir
/// is dirty). Used as the directory signature so the walker never
/// needs a per-dir metadata() round-trip on SMB.
fn name_hash(entries: &[LightEntry]) -> i64 {
    const FNV_OFFSET: u64 = 0xcbf29ce484222325;
    const FNV_PRIME: u64 = 0x100000001b3;
    let mut acc: u64 = 0;
    for e in entries {
        let mut h = FNV_OFFSET;
        for b in e.name.bytes() {
            h ^= b as u64;
            h = h.wrapping_mul(FNV_PRIME);
        }
        // Fold the type bit in so a file renamed-to-a-dir-of-the-same-
        // name still registers as a change (very edge-case but cheap).
        if e.is_dir {
            h ^= 0x55_55_55_55_55_55_55_55;
        }
        acc ^= h;
    }
    // 0 is the empty-dir signature; avoid colliding with "uninitialised".
    if acc == 0 {
        1
    } else {
        acc as i64
    }
}

fn is_recycle_bin_name(name: &str) -> bool {
    let lower = name.to_lowercase();
    lower == "#recycle"
        || lower == "$recycle.bin"
        || lower == ".trash"
        || lower.starts_with(".trash-")
        || lower == ".trashes"
        || lower == "recycler"
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::fs;
    use std::io::Write;

    /// Build a deterministic temp dir tree and return its root.
    fn build_tree() -> tempfile::TempDir {
        let dir = tempfile::tempdir().expect("temp");
        let root = dir.path();
        // root/
        //   movies/
        //     a.mkv
        //     b.mp4
        //     deeper/
        //       c.mkv
        //   shows/
        //     d.avi
        fs::create_dir_all(root.join("movies/deeper")).unwrap();
        fs::create_dir_all(root.join("shows")).unwrap();
        for p in [
            "movies/a.mkv",
            "movies/b.mp4",
            "movies/deeper/c.mkv",
            "shows/d.avi",
        ] {
            let mut f = fs::File::create(root.join(p)).unwrap();
            writeln!(f, "x").unwrap();
        }
        dir
    }

    fn touch(p: &Path) {
        // mutate the file so the parent dir's mtime advances even on
        // SMB/network filesystems that don't bump on inode-stable
        // writes — a quick rename round-trip is the most portable way.
        let tmp = p.with_extension("tmp_touch");
        fs::rename(p, &tmp).unwrap();
        fs::rename(&tmp, p).unwrap();
    }

    #[test]
    fn cold_cache_marks_everything_dirty() {
        let dir = build_tree();
        let sigs: HashMap<String, DirSignature> = HashMap::new();
        let r = smart_enumerate(dir.path(), 8, &sigs);
        // 4 video files total across 3 dirs (movies, movies/deeper,
        // shows) + the root itself.
        assert_eq!(r.dirty_files.len(), 4, "expected all 4 video files dirty on cold cache");
        assert!(r.clean_dirs.is_empty(), "no clean dirs on cold cache");
        // root + movies + movies/deeper + shows = 4 entries
        assert_eq!(r.new_signatures.len(), 4);
        assert!(r.dirty_dirs.len() >= 4);
    }

    #[test]
    fn warm_cache_marks_everything_clean() {
        let dir = build_tree();
        let cold = smart_enumerate(dir.path(), 8, &HashMap::new());
        let warm = smart_enumerate(dir.path(), 8, &cold.new_signatures);
        assert!(warm.dirty_files.is_empty(), "warm cache should produce no dirty files");
        assert!(warm.dirty_dirs.is_empty(), "warm cache should produce no dirty dirs");
        assert_eq!(warm.clean_dirs.len(), 4, "every dir clean on warm cache");
    }

    #[test]
    fn touching_one_subtree_marks_only_it_dirty() {
        let dir = build_tree();
        let cold = smart_enumerate(dir.path(), 8, &HashMap::new());
        // Add a new file inside movies/ — that should bump movies/'s
        // mtime + child_count but leave shows/ + movies/deeper/ alone.
        let mut f = fs::File::create(dir.path().join("movies/new.mkv")).unwrap();
        writeln!(f, "y").unwrap();
        drop(f);
        let warm = smart_enumerate(dir.path(), 8, &cold.new_signatures);
        // movies/ is dirty → its 3 files (a, b, new) become dirty.
        // root is dirty because its child count is unchanged but
        // mtime *might* have advanced — actually root mtime is NOT
        // changed by an edit two levels down on most filesystems, so
        // root may stay clean. movies/deeper and shows/ stay clean.
        let movies_dirty_files: Vec<_> = warm
            .dirty_files
            .iter()
            .filter(|p| p.to_string_lossy().contains("movies") && !p.to_string_lossy().contains("deeper"))
            .collect();
        assert!(
            movies_dirty_files.len() >= 3,
            "expected at least the 3 files in movies/ to be dirty, got {:?}",
            warm.dirty_files
        );
        let deeper_clean = warm
            .clean_dirs
            .iter()
            .any(|p| p.to_string_lossy().contains("deeper"));
        let shows_clean = warm
            .clean_dirs
            .iter()
            .any(|p| p.to_string_lossy().ends_with("shows"));
        assert!(deeper_clean, "movies/deeper should still be clean: clean_dirs={:?}", warm.clean_dirs);
        assert!(shows_clean, "shows should still be clean: clean_dirs={:?}", warm.clean_dirs);
    }

    #[test]
    fn rename_within_dir_is_detected() {
        // Renaming a file changes the entry-name set even though the
        // child_count stays the same. The hash component of the
        // signature should make this dirty.
        let dir = build_tree();
        let cold = smart_enumerate(dir.path(), 8, &HashMap::new());
        fs::rename(
            dir.path().join("movies/a.mkv"),
            dir.path().join("movies/a_renamed.mkv"),
        )
        .unwrap();
        let warm = smart_enumerate(dir.path(), 8, &cold.new_signatures);
        let movies_in_dirty: bool = warm
            .dirty_dirs
            .iter()
            .any(|p| p.to_string_lossy().ends_with("movies"));
        assert!(movies_in_dirty, "movies/ should be dirty after rename");
        let movies_in_clean: bool = warm
            .clean_dirs
            .iter()
            .any(|p| p.to_string_lossy().ends_with("movies"));
        assert!(!movies_in_clean, "movies/ should NOT be clean after rename");
    }

    #[test]
    fn unrelated_dirs_stay_clean_after_rename() {
        let dir = build_tree();
        let cold = smart_enumerate(dir.path(), 8, &HashMap::new());
        fs::rename(
            dir.path().join("movies/a.mkv"),
            dir.path().join("movies/a_renamed.mkv"),
        )
        .unwrap();
        let warm = smart_enumerate(dir.path(), 8, &cold.new_signatures);
        // shows/ and movies/deeper/ are untouched by the rename, so
        // their signatures should still match → stay clean.
        let shows_clean = warm
            .clean_dirs
            .iter()
            .any(|p| p.to_string_lossy().ends_with("shows"));
        let deeper_clean = warm
            .clean_dirs
            .iter()
            .any(|p| p.to_string_lossy().ends_with("deeper"));
        assert!(shows_clean, "shows/ should still be clean: clean_dirs={:?}", warm.clean_dirs);
        assert!(deeper_clean, "movies/deeper/ should still be clean: clean_dirs={:?}", warm.clean_dirs);
    }

    #[test]
    fn rel_key_normalises_backslashes() {
        let root = Path::new("C:\\library");
        let sub = Path::new("C:\\library\\movies\\deeper");
        let k = rel_key(root, sub);
        assert_eq!(k, "movies/deeper");
    }

    #[test]
    fn rel_key_root_itself_is_empty() {
        let root = Path::new("/library");
        assert_eq!(rel_key(root, root), "");
    }

    #[test]
    fn signature_roundtrip_through_db() {
        // Uses an in-memory SQLite DB so the test does not touch the
        // real library file.
        let dir = tempfile::tempdir().expect("temp");
        let db_path = dir.path().join("test.db");
        let db = LibraryDb::open(&db_path).expect("open db");
        {
            let conn = db.lock();
            conn.execute(
                "INSERT INTO watched_folders (path, recursive, added_at) VALUES ('X', 1, 0)",
                [],
            )
            .expect("insert folder");
        }
        let folder_id: i64 = {
            let conn = db.lock();
            conn.query_row("SELECT id FROM watched_folders WHERE path='X'", [], |r| r.get(0))
                .expect("folder id")
        };
        let mut sigs = HashMap::new();
        sigs.insert(
            "movies".to_string(),
            DirSignature {
                mtime_unix: 100,
                child_count: 2,
            },
        );
        sigs.insert(
            "movies/deeper".to_string(),
            DirSignature {
                mtime_unix: 200,
                child_count: 1,
            },
        );
        save_signatures(&db, folder_id, &sigs).expect("save");
        let loaded = load_signatures(&db, folder_id);
        assert_eq!(loaded.len(), 2);
        assert_eq!(loaded.get("movies").unwrap().mtime_unix, 100);
        assert_eq!(loaded.get("movies/deeper").unwrap().child_count, 1);
        // Saving again should replace, not duplicate.
        save_signatures(&db, folder_id, &sigs).expect("save again");
        assert_eq!(load_signatures(&db, folder_id).len(), 2);
        // Don't leave the temp file open across the drop — Windows
        // can refuse to delete the test dir otherwise.
        drop(db);
        let _ = touch; // silence unused-import warning when this test
                       // is the only one compiled (cfg-gating headaches)
    }
}
