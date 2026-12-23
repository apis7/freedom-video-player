pub mod audio_filter;
pub mod audio_replace;
pub mod stereo;
pub mod clip;
mod stream_recovery;

use libmpv2::{
    events::{Event, EventContext, PropertyData},
    Format, Mpv,
};
use libmpv2_sys::{mpv_command, mpv_handle, mpv_request_log_messages};
use std::ffi::CString;
use std::os::raw::c_char;

/// Translate a raw libmpv error code to a human-readable string. The Debug
/// repr of libmpv2's `Error::Raw(-13)` tells you nothing — this turns the
/// code into something a user can act on.
fn explain_mpv_code(code: i32) -> &'static str {
    match code {
        0 => "SUCCESS",
        -1 => "EVENT_QUEUE_FULL — too many events queued without being read",
        -2 => "NOMEM — out of memory",
        -3 => "UNINITIALIZED — libmpv handle isn't initialized",
        -4 => "INVALID_PARAMETER — bad argument; often a file path that doesn't exist or contains characters that libmpv's shell-parser splits on",
        -5 => "OPTION_NOT_FOUND — option name unknown to this libmpv build",
        -6 => "OPTION_FORMAT — option value type wrong",
        -7 => "OPTION_ERROR — option couldn't be set for some other reason",
        -8 => "PROPERTY_NOT_FOUND — property name unknown to this libmpv build",
        -9 => "PROPERTY_FORMAT — property type mismatch",
        -10 => "PROPERTY_UNAVAILABLE — property has no value right now (often no file loaded)",
        -11 => "PROPERTY_ERROR — getting/setting the property failed",
        -12 => "COMMAND — command invocation failed (bad args, libmpv refused)",
        -13 => "LOADING_FAILED — libmpv couldn't load the file (codec / demuxer / VO)",
        -14 => "AO_INIT_FAILED — audio output couldn't initialize",
        -15 => "VO_INIT_FAILED — video output couldn't initialize (wid likely wrong)",
        -16 => "NOTHING_TO_PLAY — file has no playable streams",
        -17 => "UNKNOWN_FORMAT — libmpv couldn't determine the file format",
        -18 => "UNSUPPORTED — operation not supported by this libmpv build",
        -19 => "NOT_IMPLEMENTED — feature not implemented in this libmpv build",
        -20 => "GENERIC — unspecified libmpv failure",
        _ => "unknown libmpv error code",
    }
}

/// Call `mpv_command` directly with the array-of-args form. We can't use
/// libmpv2's `Mpv::command()` for commands whose args may contain spaces —
/// 4.1 builds the string and calls `mpv_command_string` (shell-parser),
/// which mis-splits paths like "C:\Users\User\FVP items\x.mp4" on spaces.
pub(crate) fn mpv_command_array(handle: *mut mpv_handle, args: &[&str]) -> Result<(), String> {
    let cstrs: Vec<CString> = args
        .iter()
        .map(|s| CString::new(*s).map_err(|e| format!("CString conversion: {e}")))
        .collect::<Result<_, _>>()?;
    let mut ptrs: Vec<*const c_char> = cstrs.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null()); // mpv_command expects a NULL terminator
    let code = unsafe { mpv_command(handle, ptrs.as_ptr() as *mut _) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!(
            "mpv_command code={code} ({})",
            explain_mpv_code(code),
        ))
    }
}
use parking_lot::Mutex;
use serde::Serialize;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::thread::JoinHandle;
use tauri::{AppHandle, Emitter};

/// Thin wrapper over libmpv with a backing event loop that pushes property
/// changes to the frontend via Tauri events.
///
/// Architecture note: instead of the frontend polling libmpv every 100 ms,
/// libmpv pushes `PropertyChange` events whenever `time-pos`, `pause`, `speed`,
/// etc. change. A dedicated thread drains those events and emits them as the
/// `mpv-property` Tauri event. This gives the frontend ~60 Hz freshness on the
/// playhead with no polling lag.
///
/// On Windows, libmpv is embedded into an *intermediate* native child window
/// (class STATIC) we create inside the Tauri main window — see `video_subclass`.
pub struct MpvPlayer {
    mpv: Arc<Mutex<Mpv>>,
    event_thread: Mutex<Option<JoinHandle<()>>>,
    shutdown: Arc<AtomicBool>,
    /// Cached AppHandle so per-load probes can emit events back to
    /// the frontend (e.g. dimensions-probed → library row update).
    app: AppHandle,
}

impl Drop for MpvPlayer {
    fn drop(&mut self) {
        // Signal the event loop and join it BEFORE Mpv is dropped — otherwise
        // the thread's EventContext (which holds a raw pointer to the mpv
        // handle) would dereference freed memory.
        self.shutdown.store(true, Ordering::SeqCst);
        if let Some(handle) = self.event_thread.lock().take() {
            let _ = handle.join();
        }
    }
}

#[derive(Serialize, Clone, Debug)]
pub struct AudioDevice {
    pub name: String,
    pub description: String,
    pub selected: bool,
}

#[derive(Serialize, Clone, Debug)]
pub struct SubtitleTrack {
    pub id: i64,
    pub title: Option<String>,
    pub lang: Option<String>,
    pub selected: bool,
    pub external: bool,
    /// Absolute path to the external sub file (mpv property
    /// `external-filename`). None for embedded tracks. Used by the
    /// Creator-mode subs row to parse the file's entries so the
    /// timeline can render cue blocks for an autoloaded external.
    pub external_filename: Option<String>,
}

#[derive(Serialize)]
pub struct PlayerState {
    pub position: f64,
    pub duration: f64,
    pub paused: bool,
    pub volume: f64,
    pub muted: bool,
    pub has_file: bool,
    pub speed: f64,
}

#[derive(Serialize, Clone, Debug)]
pub struct Chapter {
    pub index: i64,
    pub title: String,
    pub time: f64,
    pub current: bool,
}

#[derive(Serialize, Clone)]
struct PropertyEvent {
    name: String,
    value: serde_json::Value,
}

/// Convert a libmpv `PropertyChange` event into a JSON payload we can emit.
/// Returns `None` for property types we don't handle (Node, OsdStr, etc.).
fn extract_property(ev: &Event<'_>) -> Option<PropertyEvent> {
    match ev {
        Event::PropertyChange { name, change, .. } => {
            let value = match change {
                PropertyData::Double(v) => serde_json::json!(*v),
                PropertyData::Flag(v) => serde_json::json!(*v),
                PropertyData::Int64(v) => serde_json::json!(*v),
                PropertyData::Str(s) => serde_json::json!(*s),
                _ => return None,
            };
            Some(PropertyEvent {
                name: (*name).to_string(),
                value,
            })
        }
        _ => None,
    }
}

/// Collapses floods of the same mpv log line. Lines are keyed by prefix +
/// text with digits removed, so "env_facs_q 255" and "env_facs_q 253" count
/// as the same message.
#[derive(Default)]
struct LogDedupe {
    seen: std::collections::HashMap<String, (std::time::Instant, u32)>,
}

impl LogDedupe {
    const WINDOW: std::time::Duration = std::time::Duration::from_secs(60);

    /// `Some(n)` = print it (n = similar lines hidden since the last print);
    /// `None` = suppress.
    fn admit(&mut self, prefix: &str, text: &str) -> Option<u32> {
        let key: String = format!("{prefix}|{text}").chars().filter(|c| !c.is_ascii_digit()).collect();
        let now = std::time::Instant::now();
        if self.seen.len() > 500 {
            self.seen.retain(|_, (t, _)| now.duration_since(*t) < Self::WINDOW);
        }
        match self.seen.get_mut(&key) {
            Some((t, hidden)) if now.duration_since(*t) < Self::WINDOW => {
                *hidden += 1;
                None
            }
            Some((t, hidden)) => {
                let n = *hidden;
                *t = now;
                *hidden = 0;
                Some(n)
            }
            None => {
                self.seen.insert(key, (now, 0));
                Some(0)
            }
        }
    }
}

/// Generation of the latest `load_file`. Background work started for one
/// load (first-frame watcher, dimensions probe) checks it before acting so
/// a newer load always wins.
static LOAD_GEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);

/// Re-read the playback properties the frontend mirrors and emit them once.
/// Used after libmpv reports an event-queue overflow (property-change events
/// may have been dropped). A one-off read, not polling.
fn resync_properties(mpv: &Mpv, app: &AppHandle) {
    let emit = |name: &str, value: serde_json::Value| {
        let _ = app.emit("mpv-property", PropertyEvent { name: name.to_string(), value });
    };
    if let Ok(v) = mpv.get_property::<bool>("pause") {
        emit("pause", serde_json::json!(v));
    }
    if let Ok(v) = mpv.get_property::<f64>("speed") {
        emit("speed", serde_json::json!(v));
    }
    if let Ok(v) = mpv.get_property::<bool>("mute") {
        emit("mute", serde_json::json!(v));
    }
    if let Ok(v) = mpv.get_property::<f64>("volume") {
        emit("volume", serde_json::json!(v));
    }
    if let Ok(v) = mpv.get_property::<f64>("duration") {
        emit("duration", serde_json::json!(v));
    }
    if let Ok(v) = mpv.get_property::<f64>("time-pos") {
        emit("time-pos", serde_json::json!(v));
    }
}

impl MpvPlayer {
    pub fn new(parent_hwnd: Option<i64>, app: AppHandle) -> Result<Self, String> {
        #[cfg(target_os = "windows")]
        let wid: Option<i64> = match parent_hwnd {
            Some(p) => Some(video_subclass::create_intermediate(p)? as i64),
            None => None,
        };
        #[cfg(not(target_os = "windows"))]
        let wid: Option<i64> = parent_hwnd;

        // libmpv distinguishes between OPTIONS (must be set before
        // mpv_initialize — these affect how the player starts up, like which
        // video output to use and which window to embed into) and PROPERTIES
        // (can be set anytime — playback state, OSD, input bindings, etc.).
        // Using set_property for `wid` / `vo` after init produces unpredictable
        // results: some libmpv builds silently ignore them, leaving the VO in
        // a state where loadfile returns MPV_ERROR_LOADING_FAILED.
        //
        // Only set `wid` / `vo` as init-time options — those are the ones
        // that genuinely must precede mpv_initialize (they decide which
        // video output backend libmpv picks). Everything else is a runtime
        // property and set after.
        crate::log!("playback", "init: wid={wid:?}");
        let mut mpv = Mpv::with_initializer(|init| {
            if let Some(h) = wid {
                init.set_option("wid", h)?;
                // Force vo=gpu instead of letting libmpv default to gpu-next
                // (libplacebo). gpu-next has known issues with embedded child
                // HWNDs on Windows: it initializes, the decoder produces
                // frames, but the swap-chain never makes them visible inside
                // the parent webview window — symptom is "audio plays, video
                // is black, no error in logs". vo=gpu is the older Direct3D11
                // path that has worked reliably with `wid` since mpv 0.31.
                init.set_option("vo", "gpu")?;
                init.set_option("gpu-context", "d3d11")?;
            } else {
                init.set_option("vo", "null")?;
            }
            Ok(())
        })
        .map_err(|e| format!("libmpv init failed: {e:?}"))?;
        crate::log!("playback", "mpv initialized");

        mpv.set_property("keep-open", "yes")
            .map_err(|e| format!("set keep-open failed: {e:?}"))?;
        // msg-level: get vo/decoder-level info so we can SEE when the
        // render pipeline silently rejects frames (which presents as
        // "audio plays, video is black"). Was "warn" — bumping to
        // "info" for the vo + ffmpeg modules specifically so the
        // signal-to-noise stays reasonable.
        mpv.set_property("msg-level", "all=warn,vo=info,vd=info,ffmpeg=info")
            .map_err(|e| format!("set msg-level failed: {e:?}"))?;
        // Hardware decoding: auto-safe tries DXVA2 / D3D11VA first and
        // FALLS BACK to software when the codec/profile combination
        // isn't supported by the driver. Without this set, mpv defaults
        // to `no` (always software) on some builds — which is safe but
        // slow — or to `auto` on others — which can silently fail to
        // render frames when the chosen accelerator rejects the file.
        // auto-safe is the documented "use hardware when it'll work,
        // software when it won't" mode.
        mpv.set_property("hwdec", "auto-safe")
            .map_err(|e| format!("set hwdec failed: {e:?}"))?;
        mpv.set_property("osd-level", 0i64)
            .map_err(|e| format!("set osd-level=0 failed: {e:?}"))?;
        mpv.set_property("osd-bar", "no")
            .map_err(|e| format!("set osd-bar=no failed: {e:?}"))?;
        mpv.set_property("osc", "no")
            .map_err(|e| format!("set osc=no failed: {e:?}"))?;
        mpv.set_property("input-default-bindings", "no")
            .map_err(|e| format!("set input-default-bindings=no failed: {e:?}"))?;
        mpv.set_property("input-vo-keyboard", "no")
            .map_err(|e| format!("set input-vo-keyboard=no failed: {e:?}"))?;
        mpv.set_property("input-cursor", "no")
            .map_err(|e| format!("set input-cursor=no failed: {e:?}"))?;
        mpv.set_property("hr-seek", "yes")
            .map_err(|e| format!("set hr-seek=yes failed: {e:?}"))?;
        // Allow boosting up to 150% (mpv default cap is 130).
        mpv.set_property("volume-max", 150.0f64)
            .map_err(|e| format!("set volume-max=150 failed: {e:?}"))?;
        mpv.set_property("hr-seek-framedrop", "yes")
            .map_err(|e| format!("set hr-seek-framedrop=yes failed: {e:?}"))?;

        // Demuxer cache — enable a small back-buffer so the Creator-mode
        // reverse-play button has something to walk through. We keep both
        // cache and back-buffer modest so the demuxer never out-runs the
        // pipeline (an earlier 256MiB cap caused video packets to pile up
        // against the cap and stall playback). 32MiB back ≈ ~8s of 1080p.
        mpv.set_property("cache", "yes")
            .map_err(|e| format!("set cache=yes failed: {e:?}"))?;
        mpv.set_property("demuxer-max-back-bytes", 32i64 * 1024 * 1024)
            .map_err(|e| format!("set demuxer-max-back-bytes failed: {e:?}"))?;

        // Request libmpv's internal log messages so we can see WHY loadfile
        // fails when it returns the generic MPV_ERROR_LOADING_FAILED code.
        // Level "warn" catches initialization, demuxer, and codec problems
        // without flooding stderr with verbose info.
        unsafe {
            let level = CString::new("warn").unwrap();
            mpv_request_log_messages(mpv.ctx.as_ptr(), level.as_ptr());
        }

        // Register property observers. Each observation triggers an initial
        // event with the current value, then again on every change.
        {
            let ec = mpv.event_context_mut();
            for (name, format, id) in [
                ("time-pos", Format::Double, 1u64),
                ("duration", Format::Double, 2),
                ("pause", Format::Flag, 3),
                ("speed", Format::Double, 4),
                ("volume", Format::Double, 5),
                ("mute", Format::Flag, 6),
                ("idle-active", Format::Flag, 7),
                ("play-direction", Format::String, 8),
                // eof-reached flips true when playback hits the end of the
                // file (with keep-open=yes mpv pauses on the last frame).
                // The frontend queue uses this to auto-advance / repeat.
                ("eof-reached", Format::Flag, 9),
            ] {
                ec.observe_property(name, format, id)
                    .map_err(|e| format!("observe {name} failed: {e:?}"))?;
            }
        }

        // Build a separate EventContext for the worker thread by copying the
        // raw handle. Both contexts share the same event queue; the worker is
        // the only thread that calls wait_event.
        let mut thread_event_ctx = EventContext::new(mpv.ctx);

        let shutdown = Arc::new(AtomicBool::new(false));
        let shutdown_for_thread = shutdown.clone();
        let app_for_thread = app.clone();
        let mpv = Arc::new(Mutex::new(mpv));
        let mpv_for_thread = mpv.clone();

        let event_thread = std::thread::spawn(move || {
            let mut stale = stream_recovery::StaleDetector::default();
            let mut log_dedupe = LogDedupe::default();
            while !shutdown_for_thread.load(Ordering::SeqCst) {
                match thread_event_ctx.wait_event(0.25) {
                    Some(Ok(ev)) => {
                        // Print libmpv's internal log messages so we can see
                        // demuxer/codec/init errors when loadfile fails.
                        if let Event::LogMessage { prefix, level, text, .. } = &ev {
                            // Damaged files repeat the same decoder complaint
                            // dozens of times ("aac: env_facs_q 255 is
                            // invalid") — print it once a minute with a count.
                            if let Some(repeats) = log_dedupe.admit(prefix, text) {
                                if repeats > 0 {
                                    crate::log!("mpv", "{level} {prefix}: {}  (+{repeats} similar in the last minute, hidden)", text.trim_end());
                                } else {
                                    crate::log!("mpv", "{level} {prefix}: {}", text.trim_end());
                                }
                            }
                            // Network file went stale (NAS blip) → reload it
                            // in place once the share answers again.
                            if stale.on_log(text) {
                                stream_recovery::spawn(mpv_for_thread.clone(), app_for_thread.clone());
                            }
                        }
                        if matches!(ev, Event::Shutdown) {
                            break;
                        }
                        // File-lifecycle sequence for the first-frame watcher
                        // in load_file (see load_events).
                        match &ev {
                            Event::StartFile => load_events::on_start_file(),
                            Event::FileLoaded => load_events::on_file_loaded(),
                            Event::PlaybackRestart => load_events::on_playback_restart(),
                            _ => {}
                        }
                        // libmpv2 turns "property unavailable" changes into
                        // `None` (indistinguishable from a timeout), so the
                        // frontend never hears that time-pos / duration went
                        // away when a file ends. Tell it explicitly: the old
                        // position is invalid until the next real time-pos.
                        // (An END_FILE carrying an error comes back as Err;
                        // the next file's START_FILE still resets.)
                        match &ev {
                            Event::StartFile => {
                                let _ = app_for_thread
                                    .emit("mpv-file-reset", serde_json::json!({ "reason": "start" }));
                            }
                            Event::EndFile(_) => {
                                let _ = app_for_thread
                                    .emit("mpv-file-reset", serde_json::json!({ "reason": "end" }));
                            }
                            Event::QueueOverflow => {
                                crate::log!("mpv", "WARN: event queue overflowed — resyncing playback properties");
                                resync_properties(&mpv_for_thread.lock(), &app_for_thread);
                            }
                            _ => {}
                        }
                        if let Some(payload) = extract_property(&ev) {
                            let _ = app_for_thread.emit("mpv-property", payload);
                        }
                    }
                    Some(Err(e)) => {
                        crate::log!("mpv", "event error: {e:?}");
                    }
                    None => {}
                }
            }
        });

        Ok(Self {
            mpv,
            event_thread: Mutex::new(Some(event_thread)),
            shutdown,
            app,
        })
    }

    pub fn load_file(&self, path: &str) -> Result<(), String> {
        crate::log!("playback", "loadfile: {path}");
        if !std::path::Path::new(path).exists() {
            return Err(format!(
                "The file does not exist on disk:\n  {path}\n\
                 (Was it moved or deleted between picking it and loading?)"
            ));
        }
        let metadata = std::fs::metadata(path)
            .map_err(|e| format!("Couldn't read file metadata for {path}: {e}"))?;
        crate::log!("playback", "file exists, size={} bytes", metadata.len());
        // Mute the library's notify watchers while libmpv has a file
        // open — SMB reads otherwise trigger Modify::Data events that
        // would re-fire the watched-folder scan we just finished and
        // steal bandwidth from the active playback.
        crate::library::orchestrator::set_playback_holds_file(true);
        // Snapshot the file-lifecycle sequence BEFORE queueing loadfile, so
        // the watcher below only trusts events of this load (never the
        // previous file's state, which stays readable for a moment).
        let start_seq_before = load_events::start_seq();
        {
            let mpv = self.mpv.lock();
            mpv_command_array(mpv.ctx.as_ptr(), &["loadfile", path]).map_err(|e| {
                // Nothing is loaded — don't leave library watchers muted.
                crate::library::orchestrator::set_playback_holds_file(false);
                format!(
                    "libmpv refused to load the file.\n\
                     Path: {path}\n\
                     Error: {e}\n\
                     Look for [mpv:warn] / [mpv:error] lines in the dev terminal \
                     for the specific reason (codec, demuxer, hardware accel, etc.)."
                )
            })?;
        }
        #[cfg(target_os = "windows")]
        std::thread::spawn(|| {
            // libmpv creates its render HWND asynchronously — often well
            // after 120ms on a first load or a slow (network) file. Poll
            // until it exists so click / double-click / right-click /
            // wheel on the video always get hooked.
            for attempt in 0..100 {
                std::thread::sleep(std::time::Duration::from_millis(100));
                if video_subclass::ensure_subclassed() {
                    crate::log!("playback:hwnd", "video input hook attached after ~{}ms", (attempt + 1) * 100);
                    return;
                }
            }
            crate::log!("playback:hwnd", "WARN: video input hook NOT attached after 10s — clicks on the video won't register");
        });
        // First-frame watcher. Emits `playback:video-ready` once frames are
        // actually flowing to the video output (or the file turns out to
        // have no video). Until then the frontend keeps a black cover over
        // the video slot — the window is transparent, so an mpv surface
        // that hasn't presented yet shows the desktop through it (seen on
        // slow NAS opens, where the profile fingerprint read competes for
        // bandwidth). A newer load cancels an older watcher.
        let gen = LOAD_GEN.fetch_add(1, std::sync::atomic::Ordering::AcqRel) + 1;
        {
            let mpv_arc = self.mpv.clone();
            let app = self.app.clone();
            let path_for_ready = path.to_string();
            std::thread::spawn(move || {
                let started = std::time::Instant::now();
                let emit = |has_video: bool, why: &str| {
                    crate::log!(
                        "playback",
                        "video-ready after {:?} (has_video={has_video}, {why})",
                        started.elapsed()
                    );
                    let _ = app.emit(
                        "playback:video-ready",
                        serde_json::json!({ "path": &path_for_ready, "hasVideo": has_video }),
                    );
                };
                // Event-driven (benchmark finding 4): the old watcher ignored
                // the first 300 ms and polled every 100 ms, so the cover lifted
                // ~120 ms after the first frame. Now it waits for this load's
                // own START_FILE -> FILE_LOADED -> PLAYBACK_RESTART (pushed by
                // the event thread) and checks every 10 ms.
                let mut has_video: Option<bool> = None;
                loop {
                    std::thread::sleep(std::time::Duration::from_millis(10));
                    if LOAD_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                        return;
                    }
                    if started.elapsed() > std::time::Duration::from_secs(30) {
                        emit(true, "WARN: timed out waiting for frames — uncovering anyway");
                        return;
                    }
                    let st = load_events::state();
                    // `loadfile` is queued, not instant: until START_FILE of
                    // this load and its FILE_LOADED, the PREVIOUS file's
                    // duration / fps / tracks are still readable.
                    if st.start <= start_seq_before || st.loaded != st.start {
                        continue;
                    }
                    let mpv = mpv_arc.lock();
                    if has_video.is_none() {
                        let tracks: i64 = mpv.get_property("track-list/count").unwrap_or(0);
                        has_video = Some((0..tracks).any(|i| {
                            let ty: String = mpv
                                .get_property(&format!("track-list/{i}/type"))
                                .unwrap_or_default();
                            let art: bool = mpv
                                .get_property(&format!("track-list/{i}/albumart"))
                                .unwrap_or(false);
                            ty == "video" && !art
                        }));
                    }
                    if has_video == Some(false) {
                        drop(mpv);
                        emit(false, "no video track");
                        return;
                    }
                    let configured: bool = mpv.get_property("vo-configured").unwrap_or(false);
                    let restarted = st.restarted == st.start;
                    if restarted && configured {
                        drop(mpv);
                        emit(true, "first frame (playback-restart, VO configured)");
                        return;
                    }
                    // Fallback, the old rule: frames flowing, or paused with
                    // the VO configured (first frame drawn).
                    let vf_fps: f64 = mpv.get_property("estimated-vf-fps").unwrap_or(0.0);
                    let paused: bool = mpv.get_property("pause").unwrap_or(false);
                    if started.elapsed() >= std::time::Duration::from_millis(300)
                        && (vf_fps > 0.0 || (paused && configured))
                    {
                        drop(mpv);
                        emit(true, if vf_fps > 0.0 { "frames flowing" } else { "paused, VO configured" });
                        return;
                    }
                }
            });
        }

        // Post-load video-state diagnostic. First sample at 1.5s (gives
        // libmpv time to demux, pick a decoder, and report dimensions),
        // second sample at 4s after playback has had a chance to advance
        // so we can see whether frames are actually being PRESENTED
        // (not just decoded).
        let mpv_arc = self.mpv.clone();
        let app_for_dims = self.app.clone();
        let path_for_dims = path.to_string();
        std::thread::spawn(move || {
            std::thread::sleep(std::time::Duration::from_millis(1500));
            // A newer load started during the sleep: these readings would
            // belong to that file, not to `path_for_dims`. Drop them.
            if LOAD_GEN.load(std::sync::atomic::Ordering::Acquire) != gen {
                return;
            }
            {
                let mpv = mpv_arc.lock();
                let w: i64 = mpv.get_property("dwidth").unwrap_or(-1);
                let h: i64 = mpv.get_property("dheight").unwrap_or(-1);
                let codec: String = mpv
                    .get_property::<String>("video-codec")
                    .unwrap_or_else(|_| "<none>".into());
                let hwdec_current: String = mpv
                    .get_property::<String>("hwdec-current")
                    .unwrap_or_else(|_| "<none>".into());
                let vo: String = mpv
                    .get_property::<String>("current-vo")
                    .unwrap_or_else(|_| "<none>".into());
                crate::log!(
                    "playback",
                    "post-load video state @1.5s: {w}x{h} codec={codec:?} hwdec={hwdec_current:?} vo={vo:?}"
                );
                // Capture the actual probed dimensions for the
                // library. The frontend listens to this event and
                // calls library_save_actual_resolution which
                // upgrades the row from a filename label (or empty)
                // to the real WxH. One-shot per file load; the IPC
                // command is a no-op when the row already has the
                // same value.
                let same_file = mpv.get_property::<String>("path").ok().as_deref()
                    == Some(path_for_dims.as_str());
                if w > 0
                    && h > 0
                    && same_file
                    && LOAD_GEN.load(std::sync::atomic::Ordering::Acquire) == gen
                {
                    let _ = app_for_dims.emit(
                        "playback:dimensions-probed",
                        serde_json::json!({
                            "path": &path_for_dims,
                            "width": w,
                            "height": h,
                        }),
                    );
                }
                #[cfg(target_os = "windows")]
                video_subclass::dump_hwnd_geometry("@1.5s");
            }
            // Sample again at 4s — if dropped-vo-frame-count is climbing
            // or frames-presented (vo-passes proxy) is 0, frames are being
            // produced but not displayed (render-surface problem).
            std::thread::sleep(std::time::Duration::from_millis(2500));
            {
                let mpv = mpv_arc.lock();
                let pos: f64 = mpv.get_property("time-pos").unwrap_or(-1.0);
                let frame_drops: i64 = mpv
                    .get_property("frame-drop-count")
                    .unwrap_or(-1);
                let decoder_drops: i64 = mpv
                    .get_property("decoder-frame-drop-count")
                    .unwrap_or(-1);
                let est_vf_fps: f64 = mpv
                    .get_property("estimated-vf-fps")
                    .unwrap_or(-1.0);
                let est_display_fps: f64 = mpv
                    .get_property("estimated-display-fps")
                    .unwrap_or(-1.0);
                let paused: bool = mpv.get_property("pause").unwrap_or(true);
                crate::log!(
                    "playback",
                    "post-load presentation @4s: time-pos={pos:.2} paused={paused} \
                     decoder_drops={decoder_drops} vo_drops={frame_drops} \
                     est_vf_fps={est_vf_fps:.1} est_display_fps={est_display_fps:.1}"
                );
                // -1.0 = mpv can't measure the display rate (normal for the
                // embedded d3d11 output) — NOT a presentation failure; a 30-
                // movie test confirmed video on screen every time. Only a
                // real measured 0 means frames aren't being shown.
                if pos > 0.2 && est_display_fps == 0.0 {
                    crate::log!(
                        "playback",
                        "WARN: time advancing but display_fps=0 — decoder is producing frames but the VO is NOT presenting them (HWND/swap-chain issue)."
                    );
                }
                #[cfg(target_os = "windows")]
                video_subclass::dump_hwnd_geometry("@4s");
            }
        });
        Ok(())
    }

    pub fn play(&self) -> Result<(), String> {
        crate::log!("playback", "play");
        let mpv = self.mpv.lock();
        mpv.set_property("pause", false)
            .map_err(|e| format!("play failed: {e:?}"))
    }

    pub fn pause(&self) -> Result<(), String> {
        crate::log!("playback", "pause");
        let mpv = self.mpv.lock();
        mpv.set_property("pause", true)
            .map_err(|e| format!("pause failed: {e:?}"))
    }

    /// Set the direction libmpv plays in. "forward" is the default; "backward"
    /// plays in reverse using mpv's internal frame cache. Reverse playback is
    /// CPU-intensive (full GOP decode per displayed frame) so it's best used
    /// for short scrubbing-style review in Creator mode rather than long
    /// sustained playback.
    pub fn set_play_direction(&self, direction: &str) -> Result<(), String> {
        crate::log!("playback", "set_play_direction: {direction}");
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "play-direction", direction])
            .map_err(|e| format!("set play-direction={direction} failed: {e}"))
    }

    /// Read the current play-direction value back from libmpv. Used after
    /// `set_play_direction` to confirm the change took, or by the state
    /// snapshot to populate the initial frontend state.
    pub fn get_play_direction(&self) -> String {
        let mpv = self.mpv.lock();
        mpv.get_property::<String>("play-direction")
            .unwrap_or_else(|_| "forward".to_string())
    }

    /// Override the video's displayed aspect ratio. Accepts strings like
    /// "16:9", "4:3", "2.35:1", "21:9", or "1.7778". Pass "no" (or the
    /// empty string) to clear the override and let libmpv use the video's
    /// native ratio. Persisted per-profile in the `.free` file's metadata.
    pub fn set_aspect_ratio(&self, value: &str) -> Result<(), String> {
        crate::log!("playback", "set_aspect_ratio: {value:?}");
        let mpv = self.mpv.lock();
        // Map our "auto"/"" / null sentinels to libmpv's "no" disable
        // value. Anything else passes through verbatim.
        let mpv_value = if value.is_empty() || value.eq_ignore_ascii_case("auto") {
            "no"
        } else {
            value
        };
        mpv_command_array(
            mpv.ctx.as_ptr(),
            &["set", "video-aspect-override", mpv_value],
        )
        .map_err(|e| format!("set video-aspect-override={mpv_value} failed: {e}"))
    }

    /// Extra gain in dB on top of the user's volume (mpv `volume-gain`,
    /// mpv ≥ 0.38). The audio-replace engine ducks the movie with this so
    /// the user's own volume setting (and the volume UI) never changes.
    pub fn set_volume_gain(&self, db: f64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let v = db.clamp(-96.0, 0.0);
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "volume-gain", &format!("{v:.2}")])
            .map_err(|e| format!("set volume-gain={v}: {e}"))
    }

    /// Technical details of the open file for the Movie Info → File Info
    /// section. Missing properties come back as None / 0.
    pub fn file_info(&self) -> serde_json::Value {
        let mpv = self.mpv.lock();
        let s = |k: &str| mpv.get_property::<String>(k).ok().filter(|v| !v.is_empty());
        let f = |k: &str| mpv.get_property::<f64>(k).ok().filter(|v| v.is_finite() && *v > 0.0);
        let i = |k: &str| mpv.get_property::<i64>(k).ok().filter(|v| *v > 0);
        let path = s("path");
        let size = path
            .as_deref()
            .and_then(|p| std::fs::metadata(p).ok())
            .map(|m| m.len());
        serde_json::json!({
            "path": path,
            "width": i("width"),
            "height": i("height"),
            "display_width": i("dwidth"),
            "display_height": i("dheight"),
            "fps": f("container-fps").or_else(|| f("estimated-vf-fps")),
            "duration_s": f("duration"),
            "video_codec": s("video-codec"),
            "audio_codec": s("audio-codec-name"),
            "container": s("file-format"),
            "size_bytes": size,
            "video_bitrate": f("video-bitrate"),
        })
    }

    /// The open file's path and its technical details for a profile's
    /// `payload.source` (never its name or size; the size is only used to
    /// work out the overall bitrate).
    pub fn source_details(&self) -> (Option<String>, fvp_core::profile::SourceDetails) {
        let mpv = self.mpv.lock();
        let s = |k: &str| mpv.get_property::<String>(k).ok().map(|v| v.trim().to_string()).filter(|v| !v.is_empty());
        let f = |k: &str| mpv.get_property::<f64>(k).ok().filter(|v| v.is_finite() && *v > 0.0);
        let i = |k: &str| mpv.get_property::<i64>(k).ok().filter(|v| *v > 0);
        let path = s("path");
        let duration_s = f("duration");
        let size = path.as_deref().and_then(|p| std::fs::metadata(p).ok()).map(|m| m.len());
        let bitrate_bps = match (size, duration_s) {
            (Some(b), Some(d)) if d > 0.0 => Some(((b as f64) * 8.0 / d).round() as u64),
            _ => None,
        };
        let mut audio_codecs = Vec::new();
        let count = mpv.get_property::<i64>("track-list/count").unwrap_or(0).clamp(0, 64);
        for n in 0..count {
            if s(&format!("track-list/{n}/type")).as_deref() == Some("audio") {
                if let Some(c) = s(&format!("track-list/{n}/codec")) {
                    audio_codecs.push(c.chars().take(100).collect());
                }
            }
        }
        let short = |v: Option<String>| v.map(|v| v.chars().take(100).collect::<String>());
        let fps = f("container-fps").or_else(|| f("estimated-vf-fps")).filter(|v| *v <= 1000.0);
        let src = fvp_core::profile::SourceDetails {
            width: i("width").and_then(|v| u32::try_from(v).ok()),
            height: i("height").and_then(|v| u32::try_from(v).ok()),
            duration_ms: duration_s.map(|d| (d * 1000.0).round() as u64),
            bitrate_bps,
            container: short(s("file-format")),
            video_codec: short(s("video-format").or_else(|| s("video-codec"))),
            audio_codecs,
            fps: fps.map(|v| (v * 1000.0).round() / 1000.0),
        };
        (path, src)
    }

    /// Apply (or clear, with None) the stereo-3D video filter. Software
    /// filters can't run on GPU-resident frames, so while a filter is
    /// active hardware decoding switches to its copy-back variant.
    pub fn set_stereo_filter(&self, vf: Option<&str>) -> Result<(), String> {
        crate::log!("playback", "set_stereo_filter: {vf:?}");
        let mpv = self.mpv.lock();
        let h = mpv.ctx.as_ptr();
        match vf {
            Some(f) => {
                mpv_command_array(h, &["set", "hwdec", "auto-copy-safe"])
                    .map_err(|e| format!("set hwdec=auto-copy-safe failed: {e}"))?;
                mpv_command_array(h, &["vf", "set", f])
                    .map_err(|e| format!("vf set {f} failed: {e}"))
            }
            None => {
                mpv_command_array(h, &["vf", "clr", ""])
                    .map_err(|e| format!("vf clr failed: {e}"))?;
                mpv_command_array(h, &["set", "hwdec", "auto-safe"])
                    .map_err(|e| format!("set hwdec=auto-safe failed: {e}"))
            }
        }
    }

    pub fn toggle_pause(&self) -> Result<bool, String> {
        let mpv = self.mpv.lock();
        let paused: bool = mpv
            .get_property("pause")
            .map_err(|e| format!("get pause failed: {e:?}"))?;
        let new_state = !paused;
        mpv.set_property("pause", new_state)
            .map_err(|e| format!("set pause failed: {e:?}"))?;
        Ok(!new_state)
    }

    pub fn set_volume(&self, v: f64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv.set_property("volume", v)
            .map_err(|e| format!("set volume failed: {e:?}"))
    }

    pub fn set_muted(&self, m: bool) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv.set_property("mute", m)
            .map_err(|e| format!("set mute failed: {e:?}"))
    }

    pub fn seek_absolute(&self, seconds: f64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let secs = seconds.to_string();
        mpv_command_array(mpv.ctx.as_ptr(), &["seek", &secs, "absolute"])
            .map_err(|e| format!("seek to {seconds}s failed: {e}"))
    }

    /// Fast keyframe seek, for live scrubbing (the Player seek-bar drag):
    /// lands on the nearest keyframe, ~25 ms even on 4K HEVC. The exact
    /// (hr-seek) seek is issued on release.
    pub fn seek_keyframe(&self, seconds: f64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let secs = seconds.to_string();
        mpv_command_array(mpv.ctx.as_ptr(), &["seek", &secs, "absolute+keyframes"])
            .map_err(|e| format!("keyframe seek to {seconds}s failed: {e}"))
    }

    pub fn frame_step_forward(&self) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv.command("frame-step", &[])
            .map_err(|e| format!("frame-step failed: {e:?}"))
    }

    pub fn frame_step_back(&self) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv.command("frame-back-step", &[])
            .map_err(|e| format!("frame-back-step failed: {e:?}"))
    }

    pub fn stop(&self) -> Result<(), String> {
        crate::library::orchestrator::set_playback_holds_file(false);
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["stop"])
            .map_err(|e| format!("stop command failed: {e}"))
    }

    /// Add an external subtitle file (.srt / .vtt / .ass / .ssa) to the current
    /// playback. The `"select"` flag makes mpv immediately switch to it.
    pub fn add_subtitle(&self, path: &str) -> Result<(), String> {
        crate::log!("playback", "add_subtitle: {path}");
        if !std::path::Path::new(path).exists() {
            return Err(format!("Subtitle file does not exist:\n  {path}"));
        }
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["sub-add", path, "select"])
            .map_err(|e| format!("sub-add ({path}) failed: {e}"))
    }

    /// Load `path` as the selected subtitle track, first dropping any loaded
    /// external track for `path` itself (so a re-saved file is re-read, not
    /// served from mpv's stale copy) or for `replaces` (the file it was
    /// edited from).
    pub fn replace_subtitle(&self, path: &str, replaces: Option<&str>) -> Result<(), String> {
        crate::log!("playback", "replace_subtitle: {path} (replaces {replaces:?})");
        if !std::path::Path::new(path).exists() {
            return Err(format!("Subtitle file does not exist:\n  {path}"));
        }
        let norm = |p: &str| p.replace('/', "\\").to_lowercase();
        let wanted: Vec<String> = std::iter::once(path).chain(replaces).map(norm).collect();
        let stale: Vec<i64> = self
            .tracks_of_kind("sub")
            .into_iter()
            .filter(|t| t.external)
            .filter(|t| t.external_filename.as_deref().is_some_and(|f| wanted.contains(&norm(f))))
            .map(|t| t.id)
            .collect();
        let mpv = self.mpv.lock();
        for id in stale {
            let _ = mpv_command_array(mpv.ctx.as_ptr(), &["sub-remove", &id.to_string()]);
        }
        mpv_command_array(mpv.ctx.as_ptr(), &["sub-add", path, "select"])
            .map_err(|e| format!("sub-add ({path}) failed: {e}"))
    }

    /// Switch active subtitle track by libmpv track id. Pass `None` to turn
    /// subtitles off entirely.
    pub fn set_subtitle_track(&self, id: Option<i64>) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let value = match id {
            Some(n) => n.to_string(),
            None => "no".to_string(),
        };
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "sid", &value])
            .map_err(|e| format!("set sid={value} failed: {e}"))
    }

    /// Toggle whether subtitles are currently rendered (separate from track
    /// selection — turning this off keeps the track selected but hides it).
    pub fn toggle_subtitle_visibility(&self) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["cycle", "sub-visibility"])
            .map_err(|e| format!("cycle sub-visibility failed: {e}"))
    }

    /// Explicitly set whether subtitles render. Used by the menu checkbox.
    pub fn set_subtitle_visibility(&self, visible: bool) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let v = if visible { "yes" } else { "no" };
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "sub-visibility", v])
            .map_err(|e| format!("set sub-visibility={v} failed: {e}"))
    }

    pub fn get_subtitle_visibility(&self) -> bool {
        let mpv = self.mpv.lock();
        mpv.get_property("sub-visibility").unwrap_or(true)
    }

    /// Snapshot tracks of a given mpv type (`"sub"`, `"audio"`, `"video"`).
    fn tracks_of_kind(&self, want_kind: &str) -> Vec<SubtitleTrack> {
        let mpv = self.mpv.lock();
        let count: i64 = mpv.get_property("track-list/count").unwrap_or(0);
        let mut tracks = Vec::with_capacity(count as usize);
        for i in 0..count {
            let kind: String = mpv
                .get_property(&format!("track-list/{i}/type"))
                .unwrap_or_default();
            if kind != want_kind {
                continue;
            }
            tracks.push(SubtitleTrack {
                id: mpv
                    .get_property(&format!("track-list/{i}/id"))
                    .unwrap_or(0),
                title: mpv.get_property(&format!("track-list/{i}/title")).ok(),
                lang: mpv.get_property(&format!("track-list/{i}/lang")).ok(),
                selected: mpv
                    .get_property(&format!("track-list/{i}/selected"))
                    .unwrap_or(false),
                external: mpv
                    .get_property(&format!("track-list/{i}/external"))
                    .unwrap_or(false),
                external_filename: mpv
                    .get_property(&format!("track-list/{i}/external-filename"))
                    .ok()
                    .filter(|s: &String| !s.is_empty()),
            });
        }
        tracks
    }

    pub fn subtitle_tracks(&self) -> Result<Vec<SubtitleTrack>, String> {
        Ok(self.tracks_of_kind("sub"))
    }

    pub fn audio_tracks(&self) -> Result<Vec<SubtitleTrack>, String> {
        Ok(self.tracks_of_kind("audio"))
    }

    pub fn video_tracks(&self) -> Result<Vec<SubtitleTrack>, String> {
        Ok(self.tracks_of_kind("video"))
    }

    pub fn set_audio_track(&self, id: Option<i64>) -> Result<(), String> {
        crate::log!("playback", "set_audio_track: {id:?}");
        let mpv = self.mpv.lock();
        let value = match id {
            Some(n) => n.to_string(),
            None => "no".to_string(),
        };
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "aid", &value])
            .map_err(|e| format!("set aid={value} failed: {e}"))
    }

    pub fn set_video_track(&self, id: Option<i64>) -> Result<(), String> {
        crate::log!("playback", "set_video_track: {id:?}");
        let mpv = self.mpv.lock();
        let value = match id {
            Some(n) => n.to_string(),
            None => "no".to_string(),
        };
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "vid", &value])
            .map_err(|e| format!("set vid={value} failed: {e}"))
    }

    /// Set the deinterlace flag (libmpv property `deinterlace`).
    pub fn set_deinterlace(&self, on: bool) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let v = if on { "yes" } else { "no" };
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "deinterlace", v])
            .map_err(|e| format!("set deinterlace={v} failed: {e}"))
    }

    pub fn get_deinterlace(&self) -> bool {
        let mpv = self.mpv.lock();
        mpv.get_property("deinterlace").unwrap_or(false)
    }

    // ── Player-mode playback adjustments (VLC / MPC-HC parity) ──
    // All numeric setters go through the `set <prop> <value>` command form
    // rather than `set_property`, matching the proven pattern used by
    // set_speed / set_aspect_ratio (some libmpv2 versions choke on typed
    // set_property for these).

    /// Subtitle timing offset in seconds (mpv `sub-delay`). Positive = subs
    /// appear later. Reset to 0 on each file open by the frontend.
    pub fn set_sub_delay(&self, seconds: f64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "sub-delay", &seconds.to_string()])
            .map_err(|e| format!("set sub-delay={seconds} failed: {e}"))
    }

    /// Audio timing offset in seconds (mpv `audio-delay`). Positive = audio
    /// plays later (fixes lip-sync where audio is ahead).
    pub fn set_audio_delay(&self, seconds: f64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "audio-delay", &seconds.to_string()])
            .map_err(|e| format!("set audio-delay={seconds} failed: {e}"))
    }

    /// Absolute video rotation in degrees (mpv `video-rotate`, 0/90/180/270).
    pub fn set_video_rotate(&self, degrees: i64) -> Result<(), String> {
        let d = ((degrees % 360) + 360) % 360;
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "video-rotate", &d.to_string()])
            .map_err(|e| format!("set video-rotate={d} failed: {e}"))
    }

    /// One of mpv's colour-equalizer properties (`brightness`, `contrast`,
    /// `gamma`, `saturation`, `hue`), each in the range -100..=100.
    pub fn set_video_eq(&self, kind: &str, value: i64) -> Result<(), String> {
        let prop = match kind {
            "brightness" | "contrast" | "gamma" | "saturation" | "hue" => kind,
            _ => return Err(format!("unknown video eq kind {kind:?}")),
        };
        let v = value.clamp(-100, 100);
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", prop, &v.to_string()])
            .map_err(|e| format!("set {prop}={v} failed: {e}"))
    }

    /// Subtitle font scale multiplier (mpv `sub-scale`).
    pub fn set_sub_scale(&self, scale: f64) -> Result<(), String> {
        let s = scale.clamp(0.2, 4.0);
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "sub-scale", &s.to_string()])
            .map_err(|e| format!("set sub-scale={s} failed: {e}"))
    }

    /// Subtitle vertical position (mpv `sub-pos`, 0=top .. 100=bottom, up to 150).
    pub fn set_sub_pos(&self, pos: i64) -> Result<(), String> {
        let p = pos.clamp(0, 150);
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "sub-pos", &p.to_string()])
            .map_err(|e| format!("set sub-pos={p} failed: {e}"))
    }

    /// "Night mode" — dynamic-range compression on the audio (mpv `af`) so
    /// quiet dialogue and loud effects sit closer in volume. Passing false
    /// clears the filter chain.
    ///
    /// NOTE: this shares mpv's simple `af` chain. It is independent of the
    /// snip audio overlay (which uses `lavfi-complex`); a profile that uses
    /// audio-replace / mute-dialogue may override this while it's applied.
    pub fn set_night_mode(&self, on: bool) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let value = if on {
            "dynaudnorm=f=200:g=15:p=0.9:m=20"
        } else {
            ""
        };
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "af", value])
            .map_err(|e| format!("set af (night mode) failed: {e}"))
    }

    /// Snapshot the current file's chapter list (empty if the container has
    /// no chapters).
    pub fn chapters(&self) -> Vec<Chapter> {
        let mpv = self.mpv.lock();
        let count: i64 = mpv.get_property("chapter-list/count").unwrap_or(0);
        let current: i64 = mpv.get_property("chapter").unwrap_or(-1);
        let mut out = Vec::with_capacity(count.max(0) as usize);
        for i in 0..count {
            let title: String = mpv
                .get_property(&format!("chapter-list/{i}/title"))
                .unwrap_or_default();
            let time: f64 = mpv
                .get_property(&format!("chapter-list/{i}/time"))
                .unwrap_or(0.0);
            out.push(Chapter { index: i, title, time, current: i == current });
        }
        out
    }

    /// Jump chapters relative to the current one (delta of +1 / -1).
    pub fn chapter_seek(&self, delta: i64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["add", "chapter", &delta.to_string()])
            .map_err(|e| format!("add chapter {delta} failed: {e}"))
    }

    /// Snapshot the list of available audio output devices reported by mpv.
    /// Reads `audio-device-list/count` + `audio-device-list/N/name` /
    /// `description` similar to track-list. The currently-selected one is
    /// marked `selected`.
    pub fn audio_devices(&self) -> Vec<AudioDevice> {
        let mpv = self.mpv.lock();
        let count: i64 = mpv.get_property("audio-device-list/count").unwrap_or(0);
        let current: String = mpv.get_property("audio-device").unwrap_or_default();
        let mut out = Vec::with_capacity(count as usize);
        for i in 0..count {
            let name: String = mpv
                .get_property(&format!("audio-device-list/{i}/name"))
                .unwrap_or_default();
            let description: String = mpv
                .get_property(&format!("audio-device-list/{i}/description"))
                .unwrap_or_default();
            let selected = name == current;
            out.push(AudioDevice {
                name,
                description,
                selected,
            });
        }
        out
    }

    pub fn set_audio_device(&self, name: &str) -> Result<(), String> {
        crate::log!("playback", "set_audio_device: {name}");
        let mpv = self.mpv.lock();
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "audio-device", name])
            .map_err(|e| format!("set audio-device={name} failed: {e}"))
    }

    /// Take a JPG screenshot of the current video frame (no OSD/subs) and
    /// return it as a `data:image/jpeg;base64,…` URL. Used by Freeze-frame.
    pub fn screenshot_data_url(&self) -> Result<String, String> {
        use base64::Engine;
        // Unique per call: two overlapping captures (pre-trigger + winner)
        // must never read each other's file.
        static SHOT_SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
        let seq = SHOT_SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let pid = std::process::id();
        let temp = std::env::temp_dir().join(format!("fvp_freeze_{pid}_{seq}.jpg"));
        let temp_str = temp
            .to_str()
            .ok_or_else(|| "Screenshot temp path is not valid UTF-8".to_string())?
            .to_string();
        {
            let mpv = self.mpv.lock();
            if let Err(e) =
                mpv_command_array(mpv.ctx.as_ptr(), &["screenshot-to-file", &temp_str, "video"])
            {
                let _ = std::fs::remove_file(&temp);
                return Err(format!("screenshot-to-file ({temp_str}) failed: {e}"));
            }
        }
        let read = std::fs::read(&temp);
        let _ = std::fs::remove_file(&temp);
        let bytes =
            read.map_err(|e| format!("Couldn't read screenshot at {}: {e}", temp.display()))?;
        let b64 = base64::engine::general_purpose::STANDARD.encode(&bytes);
        Ok(format!("data:image/jpeg;base64,{b64}"))
    }

    /// One-shot state snapshot. Kept for the initial fetch on startup; the
    /// streaming event bridge takes over after that.
    pub fn state(&self) -> PlayerState {
        let mpv = self.mpv.lock();
        let position: f64 = mpv.get_property("time-pos").unwrap_or(0.0);
        let duration: f64 = mpv.get_property("duration").unwrap_or(0.0);
        let paused: bool = mpv.get_property("pause").unwrap_or(true);
        let volume: f64 = mpv.get_property("volume").unwrap_or(100.0);
        let muted: bool = mpv.get_property("mute").unwrap_or(false);
        let idle: bool = mpv.get_property("idle-active").unwrap_or(true);
        let speed: f64 = mpv.get_property("speed").unwrap_or(1.0);
        PlayerState {
            position,
            duration,
            paused,
            volume,
            muted,
            has_file: !idle,
            speed,
        }
    }

    pub fn set_speed(&self, rate: f64) -> Result<(), String> {
        let mpv = self.mpv.lock();
        let r = format!("{rate}");
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "speed", &r])
            .map_err(|e| format!("set speed to {rate}× failed: {e}"))
    }

    /// Get the absolute path of the currently loaded file, if any.
    pub fn current_path(&self) -> Option<String> {
        let mpv = self.mpv.lock();
        mpv.get_property::<String>("path").ok()
    }

    /// Set the `lavfi-complex` filter graph and reload the current file so it
    /// takes effect. Preserves playback position and pause state.
    ///
    /// `graph` is the full filter-graph string as produced by
    /// `audio_replace::build`. Passing an empty string clears the overlay.
    pub fn apply_lavfi_complex(&self, graph: &str) -> Result<(), String> {
        let mpv = self.mpv.lock();

        // Snapshot state we need to restore after the reload.
        let path: String = mpv
            .get_property("path")
            .map_err(|_| "no file is currently loaded".to_string())?;

        // EARLY EXIT — if the requested graph is identical to the current
        // graph, skip the reload entirely. The expensive reload was
        // racing the initial loadfile on slow network shares and causing
        // the demuxer to read the file's header twice in rapid
        // succession — producing "missing mandatory atoms / broken
        // header" errors. Most clear-overlay calls (e.g. the frontend's
        // useAudioReplaceOverlay hook firing on every file change) come
        // in WHEN THE GRAPH IS ALREADY EMPTY, so this short-circuits
        // the unnecessary work.
        let current_graph: String = mpv
            .get_property::<String>("lavfi-complex")
            .unwrap_or_default();
        if current_graph == graph {
            crate::log!(
                "playback:lavfi",
                "apply: graph unchanged (len={} bytes) — skipping reload (path={path})",
                graph.len()
            );
            return Ok(());
        }

        let position: f64 = mpv.get_property("time-pos").unwrap_or(0.0);
        let paused: bool = mpv.get_property("pause").unwrap_or(false);

        // Diagnostic — write the full graph string so we can see what
        // libavfilter is actually being handed. Wrapped in <<< … >>> so the
        // boundaries are unambiguous even if the graph itself contains
        // newlines or terminal-special chars.
        crate::log!(
            "playback:lavfi",
            "apply: path={path} pos={position:.3}s paused={paused} graph_len={} bytes",
            graph.len()
        );
        crate::log!("playback:lavfi", ">>>BEGIN GRAPH<<<\n{graph}\n>>>END GRAPH<<<");

        // lavfi-complex must be set BEFORE the loadfile that should pick it up.
        // Set it via `set` command so libmpv treats it as an option update.
        mpv_command_array(mpv.ctx.as_ptr(), &["set", "lavfi-complex", graph])
            .map_err(|e| format!("set lavfi-complex failed: {e}"))?;

        // Echo back what mpv now has for the property so we can spot any
        // unwanted parsing/mangling between us and libavfilter.
        let echoed: String = mpv
            .get_property::<String>("lavfi-complex")
            .unwrap_or_else(|_| "<unreadable>".into());
        if echoed != graph {
            crate::log!(
                "playback:lavfi",
                "WARN: echoed back DIFFERENT from sent. sent_len={} echoed_len={}",
                graph.len(),
                echoed.len()
            );
            crate::log!("playback:lavfi", "echoed:\n{echoed}");
        } else {
            crate::log!(
                "playback:lavfi",
                "echoed back identical ({} bytes)",
                echoed.len()
            );
        }

        // Reload the same file with start=<position> so the seek happens as
        // part of the load and we don't get a black flash.
        let start_opt = format!("start={position:.3}");
        mpv_command_array(
            mpv.ctx.as_ptr(),
            &["loadfile", &path, "replace", "-1", &start_opt],
        )
        .map_err(|e| format!("loadfile (overlay reload) failed: {e}"))?;

        // Restore pause state — loadfile defaults to playing.
        if paused {
            let _ = mpv.set_property("pause", true);
        }

        Ok(())
    }
}

#[cfg(target_os = "windows")]
pub(crate) mod video_subclass {
    //! Two responsibilities on Windows:
    //!
    //! 1. **Intermediate window**: a STATIC-class child of the Tauri main
    //!    window that libmpv embeds into via `wid`. We resize this from the
    //!    frontend's reported video-area rect; libmpv tracks the intermediate
    //!    and renders to fit.
    //!
    //! 2. **Right-click forwarding**: libmpv's render window is itself a child
    //!    of the intermediate. We subclass it (replace WNDPROC) to catch
    //!    WM_RBUTTONUP and emit a Tauri event with the local coords. The
    //!    React layer then opens its own context menu at the right spot.
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};
    use std::sync::OnceLock;
    use std::time::Instant;
    use tauri::{AppHandle, Emitter};
    use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, RECT, WPARAM};
    use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
    use windows_sys::Win32::UI::WindowsAndMessaging::{
        CreateWindowExW, DefWindowProcW, EnumChildWindows, GetClientRect,
        GetMessageTime, GetWindowLongPtrW, GetWindowLongW,
        GetWindowRect, IsWindowVisible, KillTimer, SetCursor, SetTimer, SetWindowLongPtrW,
        SetWindowPos, GWL_STYLE, GWLP_WNDPROC, HTCLIENT, SWP_NOACTIVATE, SWP_NOZORDER,
        WM_LBUTTONUP, WM_MOUSEMOVE, WM_MOUSEWHEEL, WM_RBUTTONUP, WM_SETCURSOR, WM_TIMER,
        WS_CHILD, WS_VISIBLE,
    };

    type WndProcFn = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

    static ORIG_WNDPROC: AtomicUsize = AtomicUsize::new(0);
    static SUBCLASSED_HWND: AtomicUsize = AtomicUsize::new(0);
    static INTERMEDIATE_HWND: AtomicUsize = AtomicUsize::new(0);
    static APP: OnceLock<AppHandle> = OnceLock::new();

    // Cursor auto-hide over the libmpv render HWND. The webview can't style
    // this surface (separate native window), so we run the hide timer here.
    // CURSOR_AUTOHIDE is toggled by the frontend (on while fullscreen +
    // playing); CURSOR_HIDDEN tracks whether we're currently suppressing it.
    static CURSOR_AUTOHIDE: AtomicBool = AtomicBool::new(false);
    static CURSOR_HIDDEN: AtomicBool = AtomicBool::new(false);
    const CURSOR_TIMER_ID: usize = 0xC0DE;
    const CURSOR_HIDE_MS: u32 = 3000;
    // Throttle for the video-mousemove wake event (mouse moves over the mpv
    // HWND never reach the webview as DOM events, so we forward them).
    static MOVE_CLOCK: OnceLock<Instant> = OnceLock::new();
    static LAST_MOVE_EMIT_MS: AtomicU64 = AtomicU64::new(0);
    // Message-time (ms) of the previous left-button-up, for native
    // double-click detection against the OS double-click interval. mpv's
    // window class has no CS_DBLCLKS, so WM_LBUTTONDBLCLK never arrives —
    // we detect the double ourselves and emit a distinct event.
    static LAST_LUP_MS: AtomicU32 = AtomicU32::new(0);

    pub fn init(app: AppHandle) {
        let _ = APP.set(app);
    }

    /// Enable/disable cursor auto-hide over the video surface. When disabled
    /// the cursor is un-suppressed (reappears on the next mouse move); the
    /// stale timer no-ops itself on its next fire.
    pub fn set_cursor_autohide(enabled: bool) {
        CURSOR_AUTOHIDE.store(enabled, Ordering::Release);
        if !enabled {
            CURSOR_HIDDEN.store(false, Ordering::Release);
        }
    }

    pub fn create_intermediate(parent_raw: i64) -> Result<usize, String> {
        let parent = parent_raw as HWND;

        let mut rect = RECT { left: 0, top: 0, right: 0, bottom: 0 };
        unsafe { GetClientRect(parent, &mut rect); }
        let width = (rect.right - rect.left).max(100);
        let height = (rect.bottom - rect.top).max(100);

        let class: Vec<u16> = "STATIC".encode_utf16().chain(std::iter::once(0)).collect();

        let intermediate = unsafe {
            CreateWindowExW(
                0,
                class.as_ptr(),
                std::ptr::null(),
                WS_CHILD | WS_VISIBLE,
                0,
                0,
                width,
                height,
                parent,
                std::ptr::null_mut(),
                GetModuleHandleW(std::ptr::null()),
                std::ptr::null(),
            )
        };
        if intermediate.is_null() {
            let err = unsafe { windows_sys::Win32::Foundation::GetLastError() };
            return Err(format!(
                "Couldn't create the video window (CreateWindowExW failed, error {err}); \
                 the video can't be shown inside FVP."
            ));
        }
        INTERMEDIATE_HWND.store(intermediate as usize, Ordering::Release);
        Ok(intermediate as usize)
    }

    /// Read back the intermediate HWND + the mpv-created grandchild HWND
    /// geometry, visibility, and style. If width or height is 0, the
    /// frontend's useVideoAreaReporter never sized the slot — that's the
    /// "decoder running, screen black" case. If WS_VISIBLE is missing,
    /// the HWND was created hidden and ShowWindow was never called.
    pub fn dump_hwnd_geometry(label: &str) {
        let intermediate = INTERMEDIATE_HWND.load(Ordering::Acquire) as HWND;
        if intermediate.is_null() {
            crate::log!("playback:hwnd", "{label} no intermediate HWND");
            return;
        }
        let mut wr = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut cr = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let (visible, style) = unsafe {
            GetWindowRect(intermediate, &mut wr);
            GetClientRect(intermediate, &mut cr);
            (IsWindowVisible(intermediate) != 0, GetWindowLongW(intermediate, GWL_STYLE))
        };
        crate::log!(
            "playback:hwnd",
            "{label} intermediate={:p} visible={visible} style=0x{:08x} screen_rect=({},{})-({},{}) [{}x{}] client=({}x{})",
            intermediate,
            style as u32,
            wr.left, wr.top, wr.right, wr.bottom,
            wr.right - wr.left, wr.bottom - wr.top,
            cr.right - cr.left, cr.bottom - cr.top,
        );

        let mut mpv_child: HWND = std::ptr::null_mut();
        unsafe {
            EnumChildWindows(
                intermediate,
                Some(find_first_child),
                &mut mpv_child as *mut HWND as LPARAM,
            );
        }
        if mpv_child.is_null() {
            crate::log!("playback:hwnd", "{label} NO mpv child HWND found inside intermediate — libmpv hasn't created its render window");
            return;
        }
        let mut mwr = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let mut mcr = windows_sys::Win32::Foundation::RECT { left: 0, top: 0, right: 0, bottom: 0 };
        let (mvisible, mstyle) = unsafe {
            GetWindowRect(mpv_child, &mut mwr);
            GetClientRect(mpv_child, &mut mcr);
            (IsWindowVisible(mpv_child) != 0, GetWindowLongW(mpv_child, GWL_STYLE))
        };
        crate::log!(
            "playback:hwnd",
            "{label} mpv_child={:p} visible={mvisible} style=0x{:08x} screen_rect=({},{})-({},{}) [{}x{}] client=({}x{})",
            mpv_child,
            mstyle as u32,
            mwr.left, mwr.top, mwr.right, mwr.bottom,
            mwr.right - mwr.left, mwr.bottom - mwr.top,
            mcr.right - mcr.left, mcr.bottom - mcr.top,
        );
    }

    pub fn resize_intermediate(x: i32, y: i32, width: i32, height: i32) {
        let h = INTERMEDIATE_HWND.load(Ordering::Acquire) as HWND;
        if h.is_null() {
            return;
        }
        unsafe {
            SetWindowPos(
                h,
                std::ptr::null_mut(),
                x,
                y,
                width,
                height,
                SWP_NOZORDER | SWP_NOACTIVATE,
            );
        }
    }

    /// Hook the mpv render HWND. Returns true once it's hooked (now or
    /// previously), false if mpv hasn't created its window yet.
    pub fn ensure_subclassed() -> bool {
        let intermediate = INTERMEDIATE_HWND.load(Ordering::Acquire) as HWND;
        if intermediate.is_null() {
            return false;
        }

        let mut found: HWND = std::ptr::null_mut();
        unsafe {
            EnumChildWindows(
                intermediate,
                Some(find_first_child),
                &mut found as *mut HWND as LPARAM,
            );
        }
        if found.is_null() {
            return false;
        }

        let existing = SUBCLASSED_HWND.load(Ordering::Acquire);
        if existing == found as usize {
            return true;
        }

        unsafe {
            // Store the original proc BEFORE installing ours: this window's
            // messages run on libmpv's thread and can reach video_wndproc
            // the moment SetWindowLongPtrW returns — with nothing stored yet
            // they'd fall through to DefWindowProcW.
            let orig = GetWindowLongPtrW(found, GWLP_WNDPROC);
            if orig == 0 {
                return false;
            }
            if orig != video_wndproc as isize {
                ORIG_WNDPROC.store(orig as usize, Ordering::Release);
                if SetWindowLongPtrW(found, GWLP_WNDPROC, video_wndproc as isize) == 0 {
                    return false;
                }
            }
            SUBCLASSED_HWND.store(found as usize, Ordering::Release);
        }
        true
    }

    unsafe extern "system" fn find_first_child(hwnd: HWND, lparam: LPARAM) -> i32 {
        let out = lparam as *mut HWND;
        unsafe { *out = hwnd; }
        0
    }

    unsafe extern "system" fn video_wndproc(
        hwnd: HWND,
        msg: u32,
        wparam: WPARAM,
        lparam: LPARAM,
    ) -> LRESULT {
        if msg == WM_RBUTTONUP {
            let x = (lparam & 0xFFFF) as i16 as i32;
            let y = ((lparam >> 16) & 0xFFFF) as i16 as i32;
            if let Some(app) = APP.get() {
                let _ = app.emit("video-context-menu", serde_json::json!({ "x": x, "y": y }));
            }
        }
        // Left-click on the libmpv HWND → forward to frontend as a Tauri
        // event. A second up within the OS double-click interval is emitted
        // as "video-dblclick" instead of a second "video-click" so the
        // frontend can toggle fullscreen reliably (the old fixed-250ms
        // frontend debounce lost to the ~500ms OS double-click time). The
        // frontend decides whether to act (no-op in Creator Mode).
        if msg == WM_LBUTTONUP {
            // Windows default double-click interval (GetDoubleClickTime isn't
            // exposed in this windows-sys feature set; 500ms is the OS default
            // and rarely changed).
            const DOUBLE_CLICK_MS: u32 = 500;
            let now = unsafe { GetMessageTime() } as u32;
            let last = LAST_LUP_MS.swap(now, Ordering::AcqRel);
            let is_double = last != 0 && now.wrapping_sub(last) <= DOUBLE_CLICK_MS;
            if let Some(app) = APP.get() {
                if is_double {
                    // Reset so a triple-click doesn't chain into another double.
                    LAST_LUP_MS.store(0, Ordering::Release);
                    crate::log!("playback:input", "video double-click");
                    let _ = app.emit("video-dblclick", serde_json::json!({}));
                } else {
                    crate::log!("playback:input", "video click");
                    let _ = app.emit("video-click", serde_json::json!({}));
                }
            }
        }

        // Mouse moved over the video → reveal the cursor and (re)arm the
        // auto-hide timer. Also forward a throttled wake event so the
        // frontend chrome can come back (mouse moves here never produce a
        // DOM event in the webview).
        if msg == WM_MOUSEMOVE {
            CURSOR_HIDDEN.store(false, Ordering::Release);
            if CURSOR_AUTOHIDE.load(Ordering::Acquire) {
                unsafe { SetTimer(hwnd, CURSOR_TIMER_ID, CURSOR_HIDE_MS, None); }
            }
            let clock = MOVE_CLOCK.get_or_init(Instant::now);
            let now_ms = clock.elapsed().as_millis() as u64;
            if now_ms.wrapping_sub(LAST_MOVE_EMIT_MS.load(Ordering::Relaxed)) > 150 {
                LAST_MOVE_EMIT_MS.store(now_ms, Ordering::Relaxed);
                if let Some(app) = APP.get() {
                    let _ = app.emit("video-mousemove", serde_json::json!({}));
                }
            }
        }

        // Mouse wheel over the video → forward to the frontend (volume /
        // seek). High word of wparam is the signed wheel delta; low word
        // carries modifier flags (MK_SHIFT = 0x0004).
        if msg == WM_MOUSEWHEEL {
            let delta = ((wparam >> 16) & 0xFFFF) as u16 as i16 as i32;
            let shift = (wparam & 0x0004) != 0;
            if let Some(app) = APP.get() {
                let _ = app.emit(
                    "video-wheel",
                    serde_json::json!({ "delta": delta, "shift": shift }),
                );
            }
            return 0;
        }

        // Auto-hide timer elapsed → suppress the cursor until the next move.
        if msg == WM_TIMER && wparam == CURSOR_TIMER_ID {
            unsafe { KillTimer(hwnd, CURSOR_TIMER_ID); }
            if CURSOR_AUTOHIDE.load(Ordering::Acquire) {
                CURSOR_HIDDEN.store(true, Ordering::Release);
                unsafe { SetCursor(std::ptr::null_mut()); }
            }
            return 0;
        }

        // While suppressed, swallow WM_SETCURSOR over the client area and
        // force a null cursor (Windows re-sets the class cursor otherwise).
        if msg == WM_SETCURSOR
            && (lparam & 0xFFFF) as u32 == HTCLIENT
            && CURSOR_HIDDEN.load(Ordering::Acquire)
            && CURSOR_AUTOHIDE.load(Ordering::Acquire)
        {
            unsafe { SetCursor(std::ptr::null_mut()); }
            return 1;
        }

        let orig = ORIG_WNDPROC.load(Ordering::Acquire);
        if orig != 0 {
            let orig_proc: WndProcFn = unsafe { std::mem::transmute(orig) };
            unsafe { orig_proc(hwnd, msg, wparam, lparam) }
        } else {
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// File-lifecycle sequence numbers, written by the libmpv event thread and
/// read by the first-frame watcher in `load_file`. `start` counts START_FILE
/// events; `loaded` / `restarted` hold the `start` value of the file whose
/// FILE_LOADED / first PLAYBACK_RESTART was seen. Equal values = that event
/// belongs to the current file.
mod load_events {
    use std::sync::atomic::{AtomicU64, Ordering};

    static START: AtomicU64 = AtomicU64::new(0);
    static LOADED: AtomicU64 = AtomicU64::new(0);
    static RESTARTED: AtomicU64 = AtomicU64::new(0);

    pub struct State {
        pub start: u64,
        pub loaded: u64,
        pub restarted: u64,
    }

    pub fn start_seq() -> u64 {
        START.load(Ordering::Acquire)
    }

    pub fn state() -> State {
        State {
            start: START.load(Ordering::Acquire),
            loaded: LOADED.load(Ordering::Acquire),
            restarted: RESTARTED.load(Ordering::Acquire),
        }
    }

    pub fn on_start_file() {
        START.fetch_add(1, Ordering::AcqRel);
    }

    pub fn on_file_loaded() {
        LOADED.store(START.load(Ordering::Acquire), Ordering::Release);
    }

    pub fn on_playback_restart() {
        let cur = START.load(Ordering::Acquire);
        // Only a restart after this file's FILE_LOADED counts (a seek of the
        // previous file can still complete after loadfile was queued).
        if LOADED.load(Ordering::Acquire) == cur {
            RESTARTED.store(cur, Ordering::Release);
        }
    }
}
