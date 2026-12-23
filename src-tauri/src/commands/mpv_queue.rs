//! Runs the libmpv commands OFF the UI thread, one at a time, in the order
//! they arrived.
//!
//! In Tauri 2 a plain (non-async) command runs on the main thread — the
//! thread that pumps the window's messages and delivers every IPC call and
//! event. Every playback command locks the player and calls into libmpv, and
//! libmpv answers only when its core thread is free. While a file opens
//! (decoder / video-output start-up, a slow network share, a sleeping NAS)
//! that took 100-420 ms here — long enough to freeze the whole window.
//!
//! Making the commands `async` would free the UI thread but lose their
//! order (each async call is its own task), and order matters for playback
//! (seek after seek, clear-overlay then apply-overlay, pause then step).
//! So the invoke handler is wrapped: calls to the commands below are handed,
//! untouched, to one dedicated thread in arrival order and run there exactly
//! as before (same code, same results and errors back to the frontend). The
//! UI thread only queues them.

use std::sync::mpsc;
use std::sync::Arc;
use std::time::Instant;
use tauri::ipc::Invoke;
use tauri::Runtime;

/// Synchronous commands in `commands::playback` that touch libmpv.
const MPV_COMMANDS: &[&str] = &[
    "play",
    "pause",
    "toggle_pause",
    "set_play_direction",
    "get_play_direction",
    "set_aspect_ratio",
    "set_volume_gain",
    "audio_replace_log",
    "set_stereo_mode",
    "set_volume",
    "set_muted",
    "seek",
    "seek_keyframe",
    "frame_step_forward",
    "frame_step_back",
    "stop",
    "set_speed",
    "get_state",
    "set_subtitle_track",
    "toggle_subtitle_visibility",
    "set_subtitle_visibility",
    "get_subtitle_visibility",
    "subtitle_tracks",
    "audio_tracks",
    "video_tracks",
    "set_audio_track",
    "set_video_track",
    "set_deinterlace",
    "get_deinterlace",
    "audio_devices",
    "set_audio_device",
    "set_sub_delay",
    "set_audio_delay",
    "set_video_rotate",
    "set_video_eq",
    "set_sub_scale",
    "set_sub_pos",
    "set_night_mode",
    "chapters",
    "chapter_seek",
    "apply_audio_overlay",
    "clear_audio_overlay",
];

type Job = Box<dyn FnOnce() + Send>;

/// A command slower than this is logged (with its name) so a stall shows
/// up in the session log.
const SLOW_MS: u128 = 250;

pub fn is_mpv_command(name: &str) -> bool {
    MPV_COMMANDS.contains(&name)
}

/// Wrap the generated invoke handler so the libmpv commands run on the
/// dedicated "fvp-mpv-commands" thread instead of the UI thread.
pub fn wrap<R, F>(handler: F) -> impl Fn(Invoke<R>) -> bool + Send + Sync + 'static
where
    R: Runtime,
    F: Fn(Invoke<R>) -> bool + Send + Sync + 'static,
{
    let handler = Arc::new(handler);
    let (tx, rx) = mpsc::channel::<Job>();
    let spawned = std::thread::Builder::new()
        .name("fvp-mpv-commands".into())
        .spawn(move || {
            for job in rx {
                job();
            }
        });
    // If the thread can't start, run everything inline as before.
    let tx = spawned.ok().map(|_| tx);

    move |invoke: Invoke<R>| {
        let Some(tx) = tx.as_ref() else {
            return handler(invoke);
        };
        if !is_mpv_command(invoke.message.command()) {
            return handler(invoke);
        }
        let h = handler.clone();
        let job: Job = Box::new(move || {
            let name = invoke.message.command().to_string();
            let t = Instant::now();
            // A panicking command must not take the worker down with it —
            // every later libmpv call would then hang forever. Catch it and
            // answer the caller with an error (a no-op if the command had
            // already replied before panicking).
            let resolver = invoke.resolver.clone();
            let run = std::panic::AssertUnwindSafe(move || h(invoke));
            if let Err(panic) = std::panic::catch_unwind(run) {
                let what = panic
                    .downcast_ref::<&str>()
                    .map(|s| s.to_string())
                    .or_else(|| panic.downcast_ref::<String>().cloned())
                    .unwrap_or_else(|| "unknown panic".into());
                crate::log!("playback:queue", "ERROR: libmpv command '{name}' panicked: {what}");
                resolver.reject(format!("'{name}' failed internally: {what}"));
            }
            let ms = t.elapsed().as_millis();
            if ms >= SLOW_MS {
                crate::log!("playback:queue", "slow libmpv command '{name}': {ms} ms (UI thread not blocked)");
            }
        });
        // Worker gone (shutdown): run it here rather than drop the call.
        if let Err(mpsc::SendError(job)) = tx.send(job) {
            job();
        }
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn queues_only_sync_libmpv_commands() {
        assert!(is_mpv_command("seek"));
        assert!(is_mpv_command("clear_audio_overlay"));
        // Already async (own task) — must not be serialised behind libmpv.
        assert!(!is_mpv_command("open_file"));
        assert!(!is_mpv_command("screenshot"));
        assert!(!is_mpv_command("library_list_items"));
        assert!(!is_mpv_command("plugin:event|listen"));
    }
}
