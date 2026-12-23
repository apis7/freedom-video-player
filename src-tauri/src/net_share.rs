//! Fast "is this network share reachable?" check.
//!
//! Touching a path on an OFFLINE SMB share (`\\server\share\…`) blocks the
//! calling thread for ~20 s while Windows times out. When that happened on
//! the Tauri main thread (open_file) the whole app froze, and the failure
//! was misread as "file deleted" (rows flagged is_missing=1).
//!
//! `reachable(path)` probes the share root on a helper thread and waits at
//! most `PROBE_TIMEOUT`; results are cached briefly per share so repeated
//! calls are instant. What counts as "network-ish" and gets probed:
//!   - UNC paths (`\\server\share\…`, also `\\?\UNC\server\share\…`);
//!   - Windows: drive letters whose type is DRIVE_REMOTE (mapped share) or
//!     DRIVE_REMOVABLE (USB disk that may have been pulled);
//!   - Linux/macOS (e.g. a headless host on the Pi): paths under a network
//!     filesystem mount (nfs, cifs/smb, sshfs, …) or under /mnt, /media,
//!     /run/media, /net, /Volumes — the mount point is probed.
//! Everything else (fixed local disks) always counts as reachable.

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

/// `\\server\share` for a UNC path (including the `\\?\UNC\server\share`
/// long-path form), else None (local path).
pub fn share_root(path: &str) -> Option<String> {
    let p = path.replace('/', "\\");
    let rest = if let Some(r) = strip_prefix_ci(&p, "\\\\?\\UNC\\") {
        r
    } else if p.starts_with("\\\\?\\") || p.starts_with("\\\\.\\") {
        // `\\?\C:\…` / `\\.\device` — a local long path, not a share.
        return None;
    } else {
        p.strip_prefix("\\\\")?
    };
    let mut parts = rest.splitn(3, '\\');
    let server = parts.next().filter(|s| !s.is_empty())?;
    let share = parts.next().filter(|s| !s.is_empty())?;
    Some(format!("\\\\{server}\\{share}"))
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    if s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix)
    {
        Some(&s[prefix.len()..])
    } else {
        None
    }
}

/// The directory to probe for `path`, or None when it's on a fixed local
/// disk (always reachable). See the module doc for the rules.
pub fn probe_root(path: &str) -> Option<String> {
    if let Some(r) = share_root(path) {
        return Some(r);
    }
    platform_probe_root(path)
}

/// `X:\` for a drive-letter path (also `\\?\X:\…`), else None.
#[cfg(windows)]
fn drive_root(path: &str) -> Option<String> {
    let p = path.replace('/', "\\");
    let p = p.strip_prefix("\\\\?\\").unwrap_or(&p);
    let b = p.as_bytes();
    if b.len() < 2 || !b[0].is_ascii_alphabetic() || b[1] != b':' {
        return None;
    }
    Some(format!("{}:\\", (b[0] as char).to_ascii_uppercase()))
}

/// GetDriveTypeW for a drive root, cached (a local lookup, no network
/// round-trip). A mapping can change at runtime; callers only use this to
/// decide whether to probe / whether a recycle bin exists.
#[cfg(windows)]
fn drive_type(root: &str) -> u32 {
    static TYPES: OnceLock<Mutex<HashMap<String, u32>>> = OnceLock::new();
    let types = TYPES.get_or_init(|| Mutex::new(HashMap::new()));
    if let Some(t) = types.lock().ok().and_then(|m| m.get(root).copied()) {
        return t;
    }
    let wide: Vec<u16> = root.encode_utf16().chain(std::iter::once(0)).collect();
    let t = unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(wide.as_ptr()) };
    if let Ok(mut m) = types.lock() {
        m.insert(root.to_string(), t);
    }
    t
}

#[cfg_attr(not(windows), allow(dead_code))]
const DRIVE_REMOVABLE: u32 = 2;
#[cfg_attr(not(windows), allow(dead_code))]
const DRIVE_REMOTE: u32 = 4;

/// True when `path` is on a network share: a UNC path, or (Windows) a
/// mapped network drive letter (DRIVE_REMOTE). Such files have no Recycle
/// Bin, so "send to trash" means a permanent delete.
pub fn is_network_path(path: &str) -> bool {
    if share_root(path).is_some() {
        return true;
    }
    #[cfg(windows)]
    {
        if let Some(root) = drive_root(path) {
            return drive_type(&root) == DRIVE_REMOTE;
        }
    }
    false
}

#[cfg(windows)]
fn platform_probe_root(path: &str) -> Option<String> {
    let root = drive_root(path)?;
    let ty = drive_type(&root);
    if ty == DRIVE_REMOVABLE || ty == DRIVE_REMOTE {
        Some(root)
    } else {
        None
    }
}

#[cfg(not(windows))]
fn platform_probe_root(path: &str) -> Option<String> {
    if !path.starts_with('/') {
        return None;
    }
    let mounts = read_mounts();
    unix_probe_root(path, &mounts)
}

/// (mount point, fs type) from /proc/self/mounts. Reading it never
/// touches the network. Cached briefly (mounts come and go).
#[cfg(not(windows))]
fn read_mounts() -> Vec<(String, String)> {
    static M: OnceLock<Mutex<(Option<Instant>, Vec<(String, String)>)>> = OnceLock::new();
    let m = M.get_or_init(|| Mutex::new((None, Vec::new())));
    if let Ok(g) = m.lock() {
        if let Some(at) = g.0 {
            if at.elapsed() < Duration::from_secs(30) {
                return g.1.clone();
            }
        }
    }
    let list: Vec<(String, String)> = std::fs::read_to_string("/proc/self/mounts")
        .unwrap_or_default()
        .lines()
        .filter_map(|l| {
            let mut it = l.split_whitespace();
            let _dev = it.next()?;
            // Mount points escape spaces as \040.
            let mp = it.next()?.replace("\\040", " ");
            let fs = it.next()?.to_string();
            Some((mp, fs))
        })
        .collect();
    if let Ok(mut g) = m.lock() {
        *g = (Some(Instant::now()), list.clone());
    }
    list
}

/// Pure part of the non-Windows rule, testable on any OS.
#[cfg_attr(windows, allow(dead_code))]
fn unix_probe_root(path: &str, mounts: &[(String, String)]) -> Option<String> {
    const NET_FS: &[&str] = &[
        "nfs", "nfs4", "cifs", "smb3", "smbfs", "fuse.sshfs", "sshfs", "9p", "afpfs",
        "fuse.rclone", "davfs", "fuse.davfs2", "glusterfs", "ceph",
    ];
    const MOUNT_PARENTS: &[&str] = &["/mnt/", "/media/", "/run/media/", "/net/", "/Volumes/"];
    let under = |p: &str, mp: &str| {
        mp != "/" && (p == mp || p.starts_with(&format!("{}/", mp.trim_end_matches('/'))))
    };
    // Longest mount point containing the path.
    let best = mounts
        .iter()
        .filter(|(mp, _)| under(path, mp))
        .max_by_key(|(mp, _)| mp.len());
    if let Some((mp, fs)) = best {
        let in_mount_parent = MOUNT_PARENTS.iter().any(|pre| mp.starts_with(pre));
        if NET_FS.contains(&fs.as_str()) || in_mount_parent {
            return Some(mp.clone());
        }
        return None;
    }
    // No mount table entry (not Linux, or not mounted yet): use the
    // conventional mount directory, e.g. /mnt/nas or /run/media/u/disk.
    for pre in MOUNT_PARENTS {
        if let Some(rest) = path.strip_prefix(pre) {
            let depth = if *pre == "/run/media/" { 2 } else { 1 };
            let parts: Vec<&str> = rest.split('/').filter(|s| !s.is_empty()).take(depth).collect();
            if parts.len() == depth {
                return Some(format!("{}{}", pre, parts.join("/")));
            }
        }
    }
    None
}

/// True when `path` is local, or its network share answered within the
/// probe timeout (cached). False = share offline / not answering.
pub fn reachable(path: &str) -> bool {
    let Some(root) = probe_root(path) else {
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
        probe_root(path).unwrap_or_default()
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
        assert!(is_network_path(r"\\NAS\Movies\a.mkv"));
        assert!(is_network_path(r"\\?\UNC\NAS\Movies\a.mkv"));
        assert!(!is_network_path(r"\\?\C:\Movies\a.mkv"));
    }

    #[test]
    fn long_unc_form() {
        assert_eq!(share_root(r"\\?\UNC\NAS\Jay_Movies\a.mkv").as_deref(), Some(r"\\NAS\Jay_Movies"));
        assert_eq!(share_root(r"\\?\unc\NAS\Jay_Movies").as_deref(), Some(r"\\NAS\Jay_Movies"));
        assert_eq!(share_root(r"\\?\C:\Movies\a.mkv"), None);
        assert_eq!(share_root("//NAS/Jay_Movies/a.mkv").as_deref(), Some(r"\\NAS\Jay_Movies"));
    }

    #[test]
    fn unix_mounts() {
        let mounts = vec![
            ("/".to_string(), "ext4".to_string()),
            ("/mnt/nas".to_string(), "cifs".to_string()),
            ("/srv/films".to_string(), "nfs4".to_string()),
            ("/home".to_string(), "ext4".to_string()),
            ("/media/usb".to_string(), "vfat".to_string()),
        ];
        assert_eq!(unix_probe_root("/mnt/nas/Jay_Movies/a.mkv", &mounts).as_deref(), Some("/mnt/nas"));
        assert_eq!(unix_probe_root("/srv/films/a.mkv", &mounts).as_deref(), Some("/srv/films"));
        assert_eq!(unix_probe_root("/media/usb/a.mkv", &mounts).as_deref(), Some("/media/usb"));
        assert_eq!(unix_probe_root("/home/pi/a.mkv", &mounts), None);
        assert_eq!(unix_probe_root("/opt/a.mkv", &mounts), None);
        // Not mounted (yet): conventional mount dirs still get probed.
        assert_eq!(unix_probe_root("/mnt/other/a.mkv", &[]).as_deref(), Some("/mnt/other"));
        assert_eq!(unix_probe_root("/run/media/pi/disk/a.mkv", &[]).as_deref(), Some("/run/media/pi/disk"));
    }
}
