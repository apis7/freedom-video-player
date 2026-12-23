//! Auto-recover playback of a network (SMB) file after a NAS dropout.
//!
//! When the share blips, libmpv's open file handle goes stale: every read
//! fails ("partial file" / "error reading packet" / "Seek failed") even
//! after the NAS is back, and playback crawls. Reopening the file fixes it.
//! This module spots a burst of those errors, waits until the share answers
//! again, and reloads the SAME file in place at the same position, keeping
//! pause state, the selected audio/subtitle tracks and any external
//! subtitle files. The frontend just gets status events for toasts — its
//! Creator/profile state is untouched.

use libmpv2::Mpv;
use parking_lot::Mutex;
use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

use super::mpv_command_array;

/// Read errors within WINDOW that count as "the stream is stale".
const BURST: usize = 4;
const WINDOW: Duration = Duration::from_secs(10);
/// After a recovery attempt, ignore errors for this long.
const COOLDOWN: Duration = Duration::from_secs(20);
/// How long to wait for the share to come back before giving up.
const WAIT_FOR_SHARE: Duration = Duration::from_secs(300);

static RECOVERING: AtomicBool = AtomicBool::new(false);

#[derive(Default)]
pub struct StaleDetector {
    hits: VecDeque<Instant>,
    last_trigger: Option<Instant>,
}

impl StaleDetector {
    /// Feed one mpv log line. True = start a recovery now.
    pub fn on_log(&mut self, text: &str) -> bool {
        let t = text.to_ascii_lowercase();
        let is_read_error = t.contains("partial file")
            || t.contains("error reading packet")
            || t.contains("seek failed");
        if !is_read_error {
            return false;
        }
        let now = Instant::now();
        if RECOVERING.load(Ordering::SeqCst) {
            return false;
        }
        if let Some(at) = self.last_trigger {
            if now.duration_since(at) < COOLDOWN {
                return false;
            }
        }
        self.hits.push_back(now);
        while let Some(&front) = self.hits.front() {
            if now.duration_since(front) > WINDOW {
                self.hits.pop_front();
            } else {
                break;
            }
        }
        if self.hits.len() >= BURST {
            self.hits.clear();
            self.last_trigger = Some(now);
            return true;
        }
        false
    }
}

fn status(app: &AppHandle, state: &str, message: &str) {
    crate::log!("playback:recover", "{state}: {message}");
    let _ = app.emit(
        "playback:stream-recovery",
        serde_json::json!({ "state": state, "message": message }),
    );
}

struct Snapshot {
    path: String,
    pos: f64,
    aid: String,
    sid: String,
    ext_subs: Vec<String>,
}

fn snapshot(mpv: &Mpv) -> Option<Snapshot> {
    let path: String = mpv.get_property("path").ok()?;
    let pos: f64 = mpv.get_property("time-pos").unwrap_or(0.0);
    let aid: String = mpv.get_property("aid").unwrap_or_else(|_| "auto".into());
    let sid: String = mpv.get_property("sid").unwrap_or_else(|_| "auto".into());
    let count: i64 = mpv.get_property("track-list/count").unwrap_or(0);
    let mut ext_subs = Vec::new();
    for i in 0..count {
        let ty: String = mpv.get_property(&format!("track-list/{i}/type")).unwrap_or_default();
        let external: bool = mpv.get_property(&format!("track-list/{i}/external")).unwrap_or(false);
        if ty == "sub" && external {
            if let Ok(f) = mpv.get_property::<String>(&format!("track-list/{i}/external-filename")) {
                ext_subs.push(f);
            }
        }
    }
    Some(Snapshot { path, pos, aid, sid, ext_subs })
}

pub fn spawn(mpv: Arc<Mutex<Mpv>>, app: AppHandle) {
    if RECOVERING.swap(true, Ordering::SeqCst) {
        return;
    }
    /// Clears RECOVERING when dropped — also if `run` panics, so recovery
    /// can never stay switched off for the rest of the session.
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            RECOVERING.store(false, Ordering::SeqCst);
        }
    }
    let spawned = std::thread::Builder::new()
        .name("fvp-stream-recovery".into())
        .spawn(move || {
            let _reset = Reset;
            run(&mpv, &app);
        });
    if spawned.is_err() {
        RECOVERING.store(false, Ordering::SeqCst);
    }
}

fn run(mpv: &Arc<Mutex<Mpv>>, app: &AppHandle) {
    let Some(snap) = snapshot(&mpv.lock()) else {
        return;
    };
    // Only network files — a local file throwing these errors is genuinely
    // damaged, and reloading won't help.
    if crate::net_share::share_root(&snap.path).is_none() {
        crate::log!("playback:recover", "read errors on a local file — not reloading ({})", snap.path);
        return;
    }

    // Wait for the share to answer.
    let started = Instant::now();
    let mut announced = false;
    while !crate::net_share::reachable(&snap.path) {
        if !announced {
            status(app, "waiting", "Network drive dropped out — waiting for it to come back…");
            announced = true;
        }
        if started.elapsed() > WAIT_FOR_SHARE {
            status(app, "failed", "Network drive is still offline — reopen the movie once it's back.");
            return;
        }
        std::thread::sleep(Duration::from_secs(3));
    }

    status(app, "reloading", "Reconnecting to the movie…");
    let start_opt = format!("start={:.3}", snap.pos.max(0.0));
    // START_FILE count before our loadfile: "loaded" below means a
    // START_FILE after this one plus its FILE_LOADED.
    let start_seq_before;
    {
        let m = mpv.lock();
        // The wait above can last minutes. If the user stopped or opened
        // something else meanwhile, leave it alone.
        let now_path: Option<String> = m.get_property("path").ok();
        if now_path.as_deref() != Some(snap.path.as_str()) {
            crate::log!("playback:recover", "file changed while waiting — not reloading {}", snap.path);
            return;
        }
        start_seq_before = super::load_events::start_seq();
        // mpv ≥0.38 syntax: loadfile <url> <flags> <index> <options>.
        // `pause` is a player property, so it survives the reload as-is.
        if let Err(e) = mpv_command_array(m.ctx.as_ptr(), &["loadfile", &snap.path, "replace", "-1", &start_opt]) {
            drop(m);
            status(app, "failed", &format!("Couldn't reopen the movie: {e}"));
            return;
        }
    }

    // Wait for the reload's own START_FILE → FILE_LOADED (pushed by the
    // event thread). Reading `duration` instead was wrong: the OLD file's
    // duration stays readable until the new one starts. A file without a
    // duration (live stream) still gets FILE_LOADED, so it counts.
    let deadline = Instant::now() + Duration::from_secs(20);
    let loaded = loop {
        let st = super::load_events::state();
        if st.start > start_seq_before && st.loaded == st.start {
            break true;
        }
        if Instant::now() > deadline {
            break false;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    if !loaded {
        status(app, "failed", "Movie didn't reload — try reopening it.");
        return;
    }
    {
        let m = mpv.lock();
        for f in &snap.ext_subs {
            let _ = mpv_command_array(m.ctx.as_ptr(), &["sub-add", f, "auto"]);
        }
        let _ = mpv_command_array(m.ctx.as_ptr(), &["set", "aid", &snap.aid]);
        let _ = mpv_command_array(m.ctx.as_ptr(), &["set", "sid", &snap.sid]);
    }
    status(
        app,
        "recovered",
        &format!("Reconnected — resumed at {}.", fmt_clock(snap.pos)),
    );
}

fn fmt_clock(secs: f64) -> String {
    let t = secs.max(0.0) as u64;
    let (h, m, s) = (t / 3600, (t % 3600) / 60, t % 60);
    if h > 0 {
        format!("{h}:{m:02}:{s:02}")
    } else {
        format!("{m}:{s:02}")
    }
}
