pub mod compute;
pub mod phash;
// Match scoring is shared with the website (crates/fvp-core).
pub use fvp_core::fingerprint::scoring;

pub use compute::compute_for_file;
pub use scoring::{scan_folder, score_against, MatchQuality, MatchResult, MatchScore};

/// `compute_for_file` with a small in-memory cache keyed by path + size +
/// mtime, and single-flight: when two callers ask for the same file at
/// once (opening a movie fires `compute_fingerprint` and
/// `scan_folder_for_profiles` together), the second waits for the first
/// instead of opening and seeking through the file again — on a NAS that
/// halves ~9 s of reads competing with playback.
pub fn compute_cached(path: &std::path::Path) -> Result<crate::profile::format::Fingerprint, String> {
    use crate::profile::format::Fingerprint;
    use parking_lot::Mutex;
    use std::collections::HashMap;
    use std::sync::{Arc, OnceLock};
    type Key = (std::path::PathBuf, u64, Option<std::time::SystemTime>);
    static CACHE: OnceLock<Mutex<HashMap<Key, Arc<Mutex<Option<Fingerprint>>>>>> = OnceLock::new();

    let meta = std::fs::metadata(path).map_err(|e| format!("file metadata: {e}"))?;
    let key: Key = (path.to_path_buf(), meta.len(), meta.modified().ok());
    let slot = {
        let mut map = CACHE.get_or_init(|| Mutex::new(HashMap::new())).lock();
        if map.len() > 64 && !map.contains_key(&key) {
            map.clear();
        }
        map.entry(key).or_default().clone()
    };
    // Held for the whole compute: a concurrent caller for the same file
    // blocks here and then reads the finished result.
    let mut guard = slot.lock();
    if let Some(fp) = guard.as_ref() {
        return Ok(fp.clone());
    }
    let fp = compute_for_file(path)?;
    // Don't pin an incomplete result: duration 0 means the load timed out,
    // and no picture samples means the screenshots failed (worth retrying
    // on the next call rather than serving the gap for the whole session).
    if fp.duration_ms > 0 && !fp.phash_samples.is_empty() {
        *guard = Some(fp.clone());
    }
    Ok(fp)
}
