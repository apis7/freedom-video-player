//! Fast "is this network share reachable?" check.
//!
//! Touching a path on an OFFLINE SMB share (`\\server\share\…`) blocks the
//! calling thread for ~20 s while Windows times out. When that happened on
//! the Tauri main thread (open_file) the whole app froze, and the failure
//! was misread as "file deleted" (rows flagged is_missing=1).
//!
//! `reachable(path)` probes the share root on a helper thread and waits at
//! most `PROBE_TIMEOUT`; results are cached briefly per share so repeated
//! calls are instant. Local paths always count as reachable.

use std::collections::HashMap;
use std::path::Path;
use std::sync::mpsc;
use std::sync::{Mutex, OnceLock};
use std::time::{Duration, Instant};

const PROBE_TIMEOUT: Duration = Duration::from_millis(1500);
const CACHE_ONLINE: Duration = Duration::from_secs(15);
const CACHE_OFFLINE: Duration = Duration::from_secs(30);

struct Entry {
    online: bool,
    at: Instant,
}

fn cache() -> &'static Mutex<HashMap<String, Entry>> {
    static C: OnceLock<Mutex<HashMap<String, Entry>>> = OnceLock::new();
    C.get_or_init(|| Mutex::new(HashMap::new()))
}

/// `\\server\share` for a UNC path, else None (local path).
pub fn share_root(path: &str) -> Option<String> {
    let p = path.replace('/', "\\");
    let rest = p.strip_prefix("\\\\")?;
    let mut parts = rest.splitn(3, '\\');
    let server = parts.next().filter(|s| !s.is_empty())?;
    let share = parts.next().filter(|s| !s.is_empty())?;
    Some(format!("\\\\{server}\\{share}"))
}

/// True when `path` is local, or its network share answered within the
/// probe timeout (cached). False = share offline / not answering.
pub fn reachable(path: &str) -> bool {
    let Some(root) = share_root(path) else {
        return true;
    };
    if let Ok(c) = cache().lock() {
        if let Some(e) = c.get(&root) {
            let ttl = if e.online { CACHE_ONLINE } else { CACHE_OFFLINE };
            if e.at.elapsed() < ttl {
                return e.online;
            }
        }
    }
    let (tx, rx) = mpsc::channel();
    let probe_root = root.clone();
    // The probe thread may stay blocked for the full OS timeout if the
    // share is down — that's fine, nobody waits on it past PROBE_TIMEOUT.
    let _ = std::thread::Builder::new()
        .name("net-share-probe".into())
        .spawn(move || {
            let _ = tx.send(Path::new(&probe_root).is_dir());
        });
    let online = matches!(rx.recv_timeout(PROBE_TIMEOUT), Ok(true));
    if let Ok(mut c) = cache().lock() {
        c.insert(root.clone(), Entry { online, at: Instant::now() });
    }
    if !online {
        crate::log!("net-share", "{root} not reachable (no answer within {PROBE_TIMEOUT:?})");
    }
    online
}

/// Friendly error text for an unreachable share.
pub fn offline_message(path: &str) -> String {
    format!(
        "The network drive {} isn't reachable right now (offline, asleep, or disconnected). \
         Check the NAS / network and try again.",
        share_root(path).unwrap_or_default()
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn roots() {
        assert_eq!(share_root(r"\\192.168.1.5\Movies\a\b.mp4").as_deref(), Some(r"\\192.168.1.5\Movies"));
        assert_eq!(share_root(r"C:\Movies\a.mp4"), None);
        assert_eq!(share_root(r"\\server"), None);
        assert!(reachable(r"C:\anything"));
    }
}
