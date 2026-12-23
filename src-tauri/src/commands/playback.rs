use crate::playback::audio_filter::{
    build as build_effect_overlay, EffectGraph, EffectInputs,
};
use crate::library::LibraryDb;
use crate::playback::{AudioDevice, Chapter, MpvPlayer, PlayerState, SubtitleTrack};
use crate::profile::format::{Snip, SnipAction};
use tauri::{Emitter, State};

/// Highest open generation seen (see `open_file`).
static LATEST_OPEN: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
/// Serialises the loadfile + play of concurrent opens.
static OPEN_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Error returned to an open that a newer open overtook. The frontend
/// ignores completions of superseded opens anyway.
pub const OPEN_SUPERSEDED: &str = "superseded by a newer open";

/// `open_file` is async (its own task, outside the ordered libmpv queue), so
/// two quick opens could finish in either order — e.g. a slow network-share
/// probe for the first lets the second load first, then the first loads over
/// it. `gen` (increasing per open, chosen by the frontend) fixes that: an
/// open that is no longer the newest by the time it would load does nothing
/// and returns `OPEN_SUPERSEDED`. Without `gen` the call behaves as before.
#[tauri::command(async)]
pub fn open_file(
    player: State<'_, MpvPlayer>,
    db: State<'_, LibraryDb>,
    app: tauri::AppHandle,
    path: String,
    gen: Option<u64>,
) -> Result<(), String> {
    use std::sync::atomic::Ordering;
    let gen = gen.unwrap_or_else(|| LATEST_OPEN.load(Ordering::Acquire).saturating_add(1));
    LATEST_OPEN.fetch_max(gen, Ordering::AcqRel);
    let superseded = || LATEST_OPEN.load(Ordering::Acquire) > gen;
    // Lazy is_missing detection — same idea as library_reveal_in_explorer.
    // If the file is gone, flag the matching DB row(s) is_missing=1 now
    // and emit a refresh event so the UI lights up the broken thumbnail
    // (and the recovery modal will fire on the next play attempt
    // instead of letting the user try again on the same dead path).
    // load_file does its own existence check and returns a nice error,
    // but only after we've already updated the DB.
    //
    // Network share offline? Fail fast (≤1.5 s) instead of freezing the
    // main thread ~20 s on the SMB timeout — and do NOT flag the file
    // missing: it isn't gone, the drive is just unreachable.
    if !crate::net_share::reachable(&path) {
        return Err(crate::net_share::offline_message(&path));
    }
    if !std::path::Path::new(&path).exists() {
        let flagged = crate::library::index::mark_path_missing(&db, &path);
        if flagged > 0 {
            crate::log!(
                "playback",
                "open_file: file missing - flagged {flagged} row(s) is_missing=1 on demand"
            );
            let _ = app.emit("library:list-changed", ());
        }
    }
    let _order = OPEN_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    if superseded() {
        crate::log!("playback", "open_file: gen {gen} superseded before load — skipped ({path})");
        return Err(OPEN_SUPERSEDED.into());
    }
    player.load_file(&path)?;
    player.play()
}

#[tauri::command]
pub fn play(player: State<'_, MpvPlayer>) -> Result<(), String> {
    player.play()
}

#[tauri::command]
pub fn pause(player: State<'_, MpvPlayer>) -> Result<(), String> {
    player.pause()
}

#[tauri::command]
pub fn set_play_direction(
    player: State<'_, MpvPlayer>,
    direction: String,
) -> Result<(), String> {
    if direction != "forward" && direction != "backward" {
        return Err(format!(
            "invalid direction {direction:?}; expected \"forward\" or \"backward\""
        ));
    }
    player.set_play_direction(&direction)
}

#[tauri::command]
pub fn get_play_direction(player: State<'_, MpvPlayer>) -> String {
    player.get_play_direction()
}

#[tauri::command]
pub fn set_aspect_ratio(
    player: State<'_, MpvPlayer>,
    value: String,
) -> Result<(), String> {
    if value.chars().count() > 32 {
        return Err("aspect ratio value too long".into());
    }
    player.set_aspect_ratio(&value)
}

#[tauri::command]
pub fn toggle_pause(player: State<'_, MpvPlayer>) -> Result<bool, String> {
    player.toggle_pause()
}

#[tauri::command]
pub fn set_volume(player: State<'_, MpvPlayer>, volume: f64) -> Result<(), String> {
    player.set_volume(volume)
}

#[tauri::command]
pub fn set_muted(player: State<'_, MpvPlayer>, muted: bool) -> Result<(), String> {
    player.set_muted(muted)
}

#[tauri::command]
pub fn seek(player: State<'_, MpvPlayer>, seconds: f64) -> Result<(), String> {
    player.seek_absolute(seconds)
}

/// Keyframe seek used while scrubbing the seek bar (exact seek on release).
#[tauri::command]
pub fn seek_keyframe(player: State<'_, MpvPlayer>, seconds: f64) -> Result<(), String> {
    player.seek_keyframe(seconds)
}

#[tauri::command]
pub fn frame_step_forward(player: State<'_, MpvPlayer>) -> Result<(), String> {
    player.frame_step_forward()
}

#[tauri::command]
pub fn frame_step_back(player: State<'_, MpvPlayer>) -> Result<(), String> {
    player.frame_step_back()
}

#[tauri::command]
pub fn stop(player: State<'_, MpvPlayer>) -> Result<(), String> {
    player.stop()
}

#[tauri::command(async)]
pub fn screenshot(player: State<'_, MpvPlayer>) -> Result<String, String> {
    player.screenshot_data_url()
}

#[tauri::command]
pub fn set_speed(player: State<'_, MpvPlayer>, rate: f64) -> Result<(), String> {
    player.set_speed(rate)
}

#[tauri::command]
pub fn get_state(player: State<'_, MpvPlayer>) -> PlayerState {
    player.state()
}

#[tauri::command(async)]
pub fn add_subtitle(player: State<'_, MpvPlayer>, path: String) -> Result<(), String> {
    player.add_subtitle(&path)
}

#[tauri::command(async)]
pub fn replace_subtitle(
    player: State<'_, MpvPlayer>,
    path: String,
    replaces: Option<String>,
) -> Result<(), String> {
    player.replace_subtitle(&path, replaces.as_deref())
}

#[tauri::command]
pub fn set_subtitle_track(
    player: State<'_, MpvPlayer>,
    id: Option<i64>,
) -> Result<(), String> {
    player.set_subtitle_track(id)
}

#[tauri::command]
pub fn toggle_subtitle_visibility(player: State<'_, MpvPlayer>) -> Result<(), String> {
    player.toggle_subtitle_visibility()
}

#[tauri::command]
pub fn set_subtitle_visibility(
    player: State<'_, MpvPlayer>,
    visible: bool,
) -> Result<(), String> {
    player.set_subtitle_visibility(visible)
}

#[tauri::command]
pub fn get_subtitle_visibility(player: State<'_, MpvPlayer>) -> bool {
    player.get_subtitle_visibility()
}

#[tauri::command]
pub fn subtitle_tracks(player: State<'_, MpvPlayer>) -> Result<Vec<SubtitleTrack>, String> {
    player.subtitle_tracks()
}

#[tauri::command]
pub fn audio_tracks(player: State<'_, MpvPlayer>) -> Result<Vec<SubtitleTrack>, String> {
    player.audio_tracks()
}

#[tauri::command]
pub fn video_tracks(player: State<'_, MpvPlayer>) -> Result<Vec<SubtitleTrack>, String> {
    player.video_tracks()
}

#[tauri::command]
pub fn set_audio_track(player: State<'_, MpvPlayer>, id: Option<i64>) -> Result<(), String> {
    player.set_audio_track(id)
}

#[tauri::command]
pub fn set_video_track(player: State<'_, MpvPlayer>, id: Option<i64>) -> Result<(), String> {
    player.set_video_track(id)
}

#[tauri::command]
pub fn set_deinterlace(player: State<'_, MpvPlayer>, on: bool) -> Result<(), String> {
    player.set_deinterlace(on)
}

#[tauri::command]
pub fn get_deinterlace(player: State<'_, MpvPlayer>) -> bool {
    player.get_deinterlace()
}

#[tauri::command]
pub fn audio_devices(player: State<'_, MpvPlayer>) -> Vec<AudioDevice> {
    player.audio_devices()
}

#[tauri::command]
pub fn set_audio_device(player: State<'_, MpvPlayer>, name: String) -> Result<(), String> {
    player.set_audio_device(&name)
}

#[tauri::command]
pub fn set_sub_delay(player: State<'_, MpvPlayer>, seconds: f64) -> Result<(), String> {
    player.set_sub_delay(seconds)
}

#[tauri::command]
pub fn set_audio_delay(player: State<'_, MpvPlayer>, seconds: f64) -> Result<(), String> {
    player.set_audio_delay(seconds)
}

#[tauri::command]
pub fn set_video_rotate(player: State<'_, MpvPlayer>, degrees: i64) -> Result<(), String> {
    player.set_video_rotate(degrees)
}

#[tauri::command]
pub fn set_video_eq(
    player: State<'_, MpvPlayer>,
    kind: String,
    value: i64,
) -> Result<(), String> {
    player.set_video_eq(&kind, value)
}

#[tauri::command]
pub fn set_sub_scale(player: State<'_, MpvPlayer>, scale: f64) -> Result<(), String> {
    player.set_sub_scale(scale)
}

#[tauri::command]
pub fn set_sub_pos(player: State<'_, MpvPlayer>, pos: i64) -> Result<(), String> {
    player.set_sub_pos(pos)
}

#[tauri::command]
pub fn set_night_mode(player: State<'_, MpvPlayer>, on: bool) -> Result<(), String> {
    player.set_night_mode(on)
}

#[tauri::command]
pub fn chapters(player: State<'_, MpvPlayer>) -> Vec<Chapter> {
    player.chapters()
}

/// Sort key that pads digit runs so "ep2" orders before "ep10".
fn natural_key(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 8);
    let mut num = String::new();
    for ch in s.to_lowercase().chars() {
        if ch.is_ascii_digit() {
            num.push(ch);
        } else {
            if !num.is_empty() {
                out.push_str(&format!("{num:0>12}"));
                num.clear();
            }
            out.push(ch);
        }
    }
    if !num.is_empty() {
        out.push_str(&format!("{num:0>12}"));
    }
    out
}

/// List playable media files in the same folder as `path` (sorted
/// naturally). Used to build the Player-mode queue for Next/Previous.
#[tauri::command(async)]
pub fn list_sibling_media(path: String) -> Vec<String> {
    const EXTS: &[&str] = &[
        "mkv", "mp4", "avi", "mov", "m4v", "webm", "wmv", "flv", "mpg", "mpeg", "ts", "m2ts",
        "mp3", "flac", "wav", "ogg", "opus", "m4a", "aac",
    ];
    let p = std::path::Path::new(&path);
    let dir = match p.parent() {
        Some(d) => d,
        None => return vec![path],
    };
    let mut files: Vec<String> = match std::fs::read_dir(dir) {
        Ok(rd) => rd
            .filter_map(|e| e.ok())
            .filter(|e| e.file_type().map(|t| t.is_file()).unwrap_or(false))
            .map(|e| e.path())
            .filter(|pp| {
                pp.extension()
                    .and_then(|x| x.to_str())
                    .map(|x| EXTS.contains(&x.to_lowercase().as_str()))
                    .unwrap_or(false)
            })
            .filter_map(|pp| pp.to_str().map(|s| s.to_string()))
            .collect(),
        Err(_) => return vec![path],
    };
    files.sort_by_key(|f| natural_key(f));
    if files.is_empty() {
        vec![path]
    } else {
        files
    }
}

#[tauri::command]
pub fn chapter_seek(player: State<'_, MpvPlayer>, delta: i64) -> Result<(), String> {
    player.chapter_seek(delta)
}

/// Apply (or clear) the audio-replace overlay for the currently loaded file.
///
/// Builds a `--lavfi-complex` filter graph from the supplied snip list and
/// asks libmpv to reload the current file with that graph in place. Passing
/// an empty `snips` list (or a list with no usable audio-replace snips)
/// clears the overlay and reloads the file in plain mode.
///
/// Returns true if an overlay was applied, false if cleared.
#[tauri::command]
pub fn apply_audio_overlay(
    player: State<'_, MpvPlayer>,
    snips: Vec<Snip>,
    file_duration_ms: u64,
) -> Result<bool, String> {
    let ar_count = snips
        .iter()
        .filter(|s| matches!(s.action, SnipAction::AudioReplace { .. }))
        .count();
    let eff_count = snips
        .iter()
        .filter(|s| {
            matches!(
                s.action,
                SnipAction::MuteDialogue { .. }
                    | SnipAction::AudioBlur { .. }
                    | SnipAction::CropVideo { .. }
            )
        })
        .count();
    crate::log!(
        "overlay",
        "apply_audio_overlay called: total_snips={} audio_replace={} effect_filters={} duration_ms={}",
        snips.len(),
        ar_count,
        eff_count,
        file_duration_ms
    );

    let path = player.current_path().ok_or_else(|| {
        crate::log!("overlay", "ERROR: no file currently loaded");
        "no file currently loaded".to_string()
    })?;
    crate::log!("overlay", "target file: {path}");

    // Audio-replace snips are NO LONGER part of this filter graph — they
    // play as pre-rendered clips via the frontend audio-replace engine
    // (see extract_audio_clip). They used to take over the graph and
    // switch off every Remove-Dialogue / Audio-Blur / Crop snip in the
    // same profile; now the effect graph is built regardless.
    let _ = ar_count;

    // Effect-filter graph (mute_dialogue / audio_blur / crop_video).
    if eff_count > 0 {
        let g = build_effect_overlay(EffectInputs {
            file_duration_ms,
            snips: &snips,
        });
        return match g {
            EffectGraph::Graph(s) => {
                crate::log!(
                    "overlay",
                    "effect-filter graph built ({} bytes) — applying",
                    s.len()
                );
                player.apply_lavfi_complex(&s)?;
                crate::log!("overlay", "apply_audio_overlay OK (effect-filter overlay engaged)");
                Ok(true)
            }
            EffectGraph::None => {
                crate::log!(
                    "overlay",
                    "no usable effect-filter snips after validation — clearing overlay"
                );
                player.apply_lavfi_complex("")?;
                Ok(false)
            }
        };
    }

    crate::log!("overlay", "no overlay-needing snips at all — clearing overlay");
    player.apply_lavfi_complex("")?;
    Ok(false)
}

/// Clear the audio-replace overlay without rebuilding it from snips. Calls
/// the same reload path with an empty filter graph.
#[tauri::command]
pub fn clear_audio_overlay(player: State<'_, MpvPlayer>) -> Result<(), String> {
    crate::log!("overlay", "clear_audio_overlay called");
    if player.current_path().is_none() {
        crate::log!("overlay", "no file loaded — nothing to clear");
        return Ok(());
    }
    let r = player.apply_lavfi_complex("");
    match &r {
        Ok(()) => crate::log!("overlay", "clear_audio_overlay OK"),
        Err(e) => crate::log!("overlay", "clear_audio_overlay FAILED: {e}"),
    }
    r
}

// ── Stereo 3D ──────────────────────────────────────────────────────────

#[derive(serde::Serialize)]
pub struct StereoInfo {
    /// "sbs_half" | "sbs_full" | "ou_half" | "ou_full" | "none"
    pub layout: String,
    /// "library" (cached) | "filename" | "metadata" | "picture" | …
    pub source: String,
}

/// Library row for this exact path → (identity_id, stored layout).
fn library_lookup(app: &tauri::AppHandle, path: &str) -> Option<(i64, Option<String>)> {
    use tauri::Manager;
    let db = app.try_state::<crate::library::LibraryDb>()?;
    let conn = db.lock();
    conn.query_row(
        "SELECT i.id, i.stereo_layout
           FROM library_files f JOIN library_identities i ON i.id = f.identity_id
          WHERE f.path = ?1",
        rusqlite::params![path],
        |r| Ok((r.get::<_, i64>(0)?, r.get::<_, Option<String>>(1)?)),
    )
    .ok()
}

/// Work out whether a file is stereo 3D and in which layout. Uses the
/// library's stored answer when there is one; otherwise runs the
/// three-layer detector (filename → metadata → picture check, ~1-3 s,
/// off the UI thread) and stores the result back into the library.
/// `force` skips the stored answer (re-detect).
#[tauri::command]
pub async fn detect_stereo(
    app: tauri::AppHandle,
    path: String,
    force: Option<bool>,
) -> Result<StereoInfo, String> {
    let row = library_lookup(&app, &path);
    if !force.unwrap_or(false) {
        if let Some((_, Some(stored))) = &row {
            return Ok(StereoInfo { layout: stored.clone(), source: "library".into() });
        }
    }
    let p = path.clone();
    let det = tauri::async_runtime::spawn_blocking(move || {
        crate::playback::stereo::detect(std::path::Path::new(&p))
    })
    .await
    .map_err(|e| format!("stereo detect task: {e}"))?;
    if let Some((identity_id, _)) = row {
        use tauri::Manager;
        if let Some(db) = app.try_state::<crate::library::LibraryDb>() {
            crate::library::stereo_worker::store(&db, identity_id, det.layout);
        }
    }
    Ok(StereoInfo { layout: det.layout.as_str().into(), source: det.source })
}

/// User override of a file's layout (Video → 3D → Layout). Saved to the
/// library so it sticks across sessions and devices.
#[tauri::command(async)]
pub fn set_stereo_layout_for_path(
    app: tauri::AppHandle,
    path: String,
    layout: String,
) -> Result<(), String> {
    let l = crate::playback::stereo::Layout::parse(&layout)
        .ok_or_else(|| format!("unknown layout {layout:?}"))?;
    if let Some((identity_id, _)) = library_lookup(&app, &path) {
        use tauri::Manager;
        if let Some(db) = app.try_state::<crate::library::LibraryDb>() {
            crate::library::stereo_worker::store(&db, identity_id, l);
        }
    }
    Ok(())
}

/// Apply a viewing mode for the current file.
/// mode: "anaglyph" | "2d" | "interleaved" | "passthrough".
#[tauri::command]
pub fn set_stereo_mode(
    player: State<'_, MpvPlayer>,
    layout: String,
    mode: String,
) -> Result<(), String> {
    let l = crate::playback::stereo::Layout::parse(&layout)
        .ok_or_else(|| format!("unknown layout {layout:?}"))?;
    let vf = crate::playback::stereo::vf_for(l, &mode);
    player.set_stereo_filter(vf.as_deref())
}

/// Movie Info → File Info: path, dimensions, FPS, duration, codecs, size.
#[tauri::command(async)]
pub fn get_file_info(player: State<'_, MpvPlayer>) -> serde_json::Value {
    player.file_info()
}

/// `{ path, source }`: the open file's details for a profile's
/// `payload.source` (resolution, length, bitrate, format, codecs, fps).
#[tauri::command(async)]
pub fn get_source_details(player: State<'_, MpvPlayer>) -> serde_json::Value {
    let (path, source) = player.source_details();
    serde_json::json!({ "path": path, "source": source })
}

// ── Audio-replace engine support ─────────────────────────────────────────

/// Cut `[start, end)` seconds of `path`'s audio to WAV bytes (16-bit
/// stereo) with a separate decoder. Returned raw (ArrayBuffer in JS).
#[tauri::command]
pub async fn extract_audio_clip(
    path: String,
    start: f64,
    end: f64,
) -> Result<tauri::ipc::Response, String> {
    let t0 = std::time::Instant::now();
    let p = path.clone();
    let bytes = tauri::async_runtime::spawn_blocking(move || {
        crate::playback::clip::extract_wav(&p, start, end)
    })
    .await
    .map_err(|e| format!("clip task: {e}"))??;
    crate::log!(
        "audio-replace",
        "clip {start:.2}–{end:.2} s cut in {:?} ({} KB)",
        t0.elapsed(),
        bytes.len() / 1024
    );
    Ok(tauri::ipc::Response::new(bytes))
}

/// Duck the movie's audio by `db` (≤ 0) without touching the user volume.
#[tauri::command]
pub fn set_volume_gain(player: State<'_, MpvPlayer>, db: f64) -> Result<(), String> {
    player.set_volume_gain(db)
}

/// Frontend → terminal log line for the audio-replace engine.
#[tauri::command]
pub fn audio_replace_log(msg: String) {
    crate::log!("audio-replace", "{}", msg.chars().take(400).collect::<String>());
}
