//! FVP Snip Lab — a standalone test bench for experimental snip types.
//!
//! Deliberately tiny and separate from FVP:
//!   * libmpv plays the video in ITS OWN window (no embedding tricks).
//!   * Property changes (time-pos, pause, speed, volume, …) are pushed to
//!     the control window as `lab-prop` events — same model FVP uses.
//!   * `lab_extract_audio` cuts a time range of a file to WAV bytes using a
//!     throwaway libmpv with the PCM audio output (no ffmpeg needed). Used
//!     by the audio-replace experiment to pre-render replacement clips.
//!
//! Snip behavior itself lives in the frontend (`src/engines/*`) so new
//! snip types can be tried without touching Rust.

#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

use libmpv2::{
    events::{Event, EventContext, PropertyData},
    Format, Mpv,
};
use std::ffi::CString;
use std::os::raw::c_char;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{Emitter, Manager, State};

struct Lab {
    mpv: Arc<Mutex<Mpv>>,
}

fn mpv_cmd(handle: *mut libmpv2_sys::mpv_handle, args: &[&str]) -> Result<(), String> {
    let cstrs: Vec<CString> = args
        .iter()
        .map(|s| CString::new(*s).map_err(|e| e.to_string()))
        .collect::<Result<_, _>>()?;
    let mut ptrs: Vec<*const c_char> = cstrs.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let code = unsafe { libmpv2_sys::mpv_command(handle, ptrs.as_ptr() as *mut _) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("mpv command {:?} failed (code {code})", args.first()))
    }
}

fn create_player(app: tauri::AppHandle) -> Result<Arc<Mutex<Mpv>>, String> {
    let mut mpv = Mpv::with_initializer(|i| {
        // Own window — the lab doesn't embed the video.
        i.set_option("vo", "gpu")?;
        i.set_option("force-window", "yes")?;
        i.set_option("idle", "yes")?;
        i.set_option("keep-open", "yes")?;
        i.set_option("hr-seek", "yes")?;
        i.set_option("hwdec", "auto-safe")?;
        i.set_option("title", "Snip Lab — video")?;
        i.set_option("geometry", "960x540+40+60")?;
        i.set_option("input-default-bindings", "yes")?;
        i.set_option("input-vo-keyboard", "yes")?;
        i.set_option("volume-max", "150")?;
        Ok(())
    })
    .map_err(|e| format!("libmpv init: {e:?}"))?;

    {
        let ec = mpv.event_context_mut();
        for (name, fmt, id) in [
            ("time-pos", Format::Double, 1u64),
            ("duration", Format::Double, 2),
            ("pause", Format::Flag, 3),
            ("speed", Format::Double, 4),
            ("volume", Format::Double, 5),
            ("seeking", Format::Flag, 6),
            ("path", Format::String, 7),
        ] {
            ec.observe_property(name, fmt, id)
                .map_err(|e| format!("observe {name}: {e:?}"))?;
        }
    }

    // Event thread: forward property changes to the control window. The
    // player lives for the whole process, so the raw handle stays valid.
    let mut ec = EventContext::new(mpv.ctx);
    std::thread::spawn(move || loop {
        match ec.wait_event(0.5) {
            Some(Ok(Event::Shutdown)) => break,
            Some(Ok(Event::PropertyChange { name, change, .. })) => {
                let value = match change {
                    PropertyData::Double(v) => serde_json::json!(v),
                    PropertyData::Flag(v) => serde_json::json!(v),
                    PropertyData::Str(v) => serde_json::json!(v),
                    PropertyData::OsdStr(v) => serde_json::json!(v),
                    PropertyData::Int64(v) => serde_json::json!(v),
                    _ => serde_json::Value::Null,
                };
                let _ = app.emit(
                    "lab-prop",
                    serde_json::json!({ "name": name, "value": value, "t": now_ms() }),
                );
            }
            _ => {}
        }
    });
    Ok(Arc::new(Mutex::new(mpv)))
}

fn now_ms() -> f64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs_f64() * 1000.0)
        .unwrap_or(0.0)
}

#[tauri::command]
fn lab_open(lab: State<'_, Lab>, path: String) -> Result<(), String> {
    let mpv = lab.mpv.lock().map_err(|e| e.to_string())?;
    mpv_cmd(mpv.ctx.as_ptr(), &["loadfile", &path])
}

/// Current player state, read directly from mpv. The control window calls
/// this on start-up, after opening a file and periodically — property
/// events only arrive on CHANGE, so an initial value emitted before the
/// window was listening would otherwise be missed (that left the lab
/// thinking "paused" while mpv was playing).
#[tauri::command]
fn lab_get_state(lab: State<'_, Lab>) -> Result<serde_json::Value, String> {
    let mpv = lab.mpv.lock().map_err(|e| e.to_string())?;
    Ok(serde_json::json!({
        "pause": mpv.get_property::<bool>("pause").ok(),
        "timePos": mpv.get_property::<f64>("time-pos").ok(),
        "duration": mpv.get_property::<f64>("duration").ok(),
        "speed": mpv.get_property::<f64>("speed").ok(),
        "path": mpv.get_property::<String>("path").ok(),
    }))
}

#[tauri::command]
fn lab_set_pause(lab: State<'_, Lab>, paused: bool) -> Result<(), String> {
    let mpv = lab.mpv.lock().map_err(|e| e.to_string())?;
    mpv.set_property("pause", paused).map_err(|e| format!("pause: {e:?}"))
}

#[tauri::command]
fn lab_seek(lab: State<'_, Lab>, seconds: f64) -> Result<(), String> {
    let mpv = lab.mpv.lock().map_err(|e| e.to_string())?;
    mpv_cmd(mpv.ctx.as_ptr(), &["seek", &format!("{seconds:.3}"), "absolute+exact"])
}

#[tauri::command]
fn lab_set_volume(lab: State<'_, Lab>, volume: f64) -> Result<(), String> {
    let mpv = lab.mpv.lock().map_err(|e| e.to_string())?;
    let v = volume.clamp(0.0, 150.0);
    mpv_cmd(mpv.ctx.as_ptr(), &["set", "volume", &format!("{v:.2}")])
}

#[tauri::command]
fn lab_set_speed(lab: State<'_, Lab>, speed: f64) -> Result<(), String> {
    let mpv = lab.mpv.lock().map_err(|e| e.to_string())?;
    mpv_cmd(mpv.ctx.as_ptr(), &["set", "speed", &format!("{speed}")])
}

/// Cut `[start, end)` seconds of `path`'s audio to WAV bytes (stereo),
/// using a throwaway libmpv with the PCM audio output, decoding as fast
/// as possible (`untimed`). Returns raw bytes (ArrayBuffer in JS).
#[tauri::command]
async fn lab_extract_audio(path: String, start: f64, end: f64) -> Result<tauri::ipc::Response, String> {
    if !(end > start) || start < 0.0 || end - start > 120.0 {
        return Err(format!("bad range {start}..{end}"));
    }
    let bytes = tauri::async_runtime::spawn_blocking(move || extract(&path, start, end))
        .await
        .map_err(|e| format!("extract task: {e}"))??;
    Ok(tauri::ipc::Response::new(bytes))
}

fn extract(path: &str, start: f64, end: f64) -> Result<Vec<u8>, String> {
    let tmp = std::env::temp_dir().join(format!(
        "sniplab_{}_{}.wav",
        std::process::id(),
        (now_ms() as u64)
    ));
    let tmp_s = tmp.to_string_lossy().to_string();
    {
        let mpv = Mpv::with_initializer(|i| {
            i.set_option("vo", "null")?;
            i.set_option("vid", "no")?;
            i.set_option("sid", "no")?;
            i.set_option("ao", "pcm")?;
            i.set_option("ao-pcm-file", tmp_s.as_str())?;
            i.set_option("untimed", "yes")?;
            i.set_option("audio-channels", "stereo")?;
            // Plain 16-bit PCM WAV: decodable everywhere, half the size of float.
            i.set_option("audio-format", "s16")?;
            i.set_option("start", format!("{start:.3}").as_str())?;
            i.set_option("end", format!("{end:.3}").as_str())?;
            i.set_option("idle", "yes")?;
            Ok(())
        })
        .map_err(|e| format!("extract libmpv init: {e:?}"))?;
        mpv_cmd(mpv.ctx.as_ptr(), &["loadfile", path])?;
        // idle-active goes false while playing, true again when done.
        let deadline = Instant::now() + Duration::from_secs(60);
        let mut started = false;
        loop {
            let idle: bool = mpv.get_property("idle-active").unwrap_or(true);
            if !idle {
                started = true;
            } else if started {
                break;
            }
            if Instant::now() > deadline {
                return Err("extract timed out".into());
            }
            if !started && Instant::now() > deadline - Duration::from_secs(50) {
                return Err("extract: file never started (bad path / no audio?)".into());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        // Dropping mpv finalizes the WAV header.
    }
    let bytes = std::fs::read(&tmp).map_err(|e| format!("read wav: {e}"))?;
    let _ = std::fs::remove_file(&tmp);
    Ok(bytes)
}

/// Self-test arguments: `snip-lab.exe --selftest "<video>" --at 600 --len 3
/// --out report.json [--audible]`. None when not in self-test mode.
#[tauri::command]
fn lab_selftest_args() -> Option<serde_json::Value> {
    let args: Vec<String> = std::env::args().collect();
    let get = |flag: &str| {
        args.iter()
            .position(|a| a == flag)
            .and_then(|i| args.get(i + 1).cloned())
    };
    let file = get("--selftest")?;
    Some(serde_json::json!({
        "file": file,
        "at": get("--at").and_then(|v| v.parse::<f64>().ok()).unwrap_or(600.0),
        "len": get("--len").and_then(|v| v.parse::<f64>().ok()).unwrap_or(3.0),
        "out": get("--out").unwrap_or_else(|| "snip-lab-report.json".into()),
        "audible": args.iter().any(|a| a == "--audible"),
    }))
}

#[tauri::command]
fn lab_write_report(path: String, content: String) -> Result<(), String> {
    std::fs::write(&path, content).map_err(|e| format!("write {path}: {e}"))
}

#[tauri::command]
fn lab_exit(app: tauri::AppHandle) {
    app.exit(0);
}

#[tauri::command]
fn lab_set_mute(lab: State<'_, Lab>, muted: bool) -> Result<(), String> {
    let mpv = lab.mpv.lock().map_err(|e| e.to_string())?;
    mpv.set_property("mute", muted).map_err(|e| format!("mute: {e:?}"))
}

/// Recently watched files from FVP's library (read-only — never writes to
/// FVP's database). Newest first.
#[tauri::command]
fn lab_fvp_recents(limit: Option<u32>) -> Result<Vec<serde_json::Value>, String> {
    let local = std::env::var("LOCALAPPDATA").map_err(|e| e.to_string())?;
    let db = std::path::Path::new(&local).join("com.fvp.desktop").join("library.db");
    let conn = rusqlite::Connection::open_with_flags(
        &db,
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY | rusqlite::OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )
    .map_err(|e| format!("open FVP library {}: {e}", db.display()))?;
    let mut stmt = conn
        .prepare(
            "SELECT f.path, f.last_watched_at, i.movie_title
               FROM library_files f JOIN library_identities i ON i.id = f.identity_id
              WHERE f.last_watched_at IS NOT NULL
              ORDER BY f.last_watched_at DESC LIMIT ?1",
        )
        .map_err(|e| e.to_string())?;
    let rows = stmt
        .query_map([limit.unwrap_or(15)], |r| {
            Ok(serde_json::json!({
                "path": r.get::<_, String>(0)?,
                "ts": r.get::<_, i64>(1)?,
                "title": r.get::<_, Option<String>>(2)?,
            }))
        })
        .map_err(|e| e.to_string())?
        .filter_map(Result::ok)
        .collect();
    Ok(rows)
}

fn main() {
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .setup(|app| {
            let mpv = create_player(app.handle().clone())?;
            app.manage(Lab { mpv });
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            lab_open,
            lab_get_state,
            lab_set_pause,
            lab_seek,
            lab_set_volume,
            lab_set_speed,
            lab_extract_audio,
            lab_fvp_recents,
            lab_selftest_args,
            lab_write_report,
            lab_exit,
            lab_set_mute
        ])
        .run(tauri::generate_context!())
        .expect("snip lab failed to start");
}

#[cfg(test)]
mod tests {
    /// LAB_TEST_FILE="<video>" cargo test -- --ignored --nocapture
    #[test]
    #[ignore]
    fn extract_real_file() {
        let f = std::env::var("LAB_TEST_FILE").expect("set LAB_TEST_FILE");
        let t = std::time::Instant::now();
        let wav = super::extract(&f, 600.0, 607.5).expect("extract");
        assert_eq!(&wav[0..4], b"RIFF", "not a WAV");
        let channels = u16::from_le_bytes([wav[22], wav[23]]);
        let rate = u32::from_le_bytes([wav[24], wav[25], wav[26], wav[27]]);
        let bits = u16::from_le_bytes([wav[34], wav[35]]);
        let data_bytes = wav.len().saturating_sub(44) as f64;
        let secs = data_bytes / (rate as f64 * channels as f64 * (bits as f64 / 8.0));
        println!("WAV {} KB, {channels} ch, {rate} Hz, {bits}-bit, ~{secs:.2} s, took {:?}", wav.len() / 1024, t.elapsed());
        assert!((secs - 7.5).abs() < 0.3, "expected ~7.5 s of audio, got {secs:.2}");
    }
}
