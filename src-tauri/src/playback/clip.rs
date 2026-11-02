//! Audio clip extraction for the audio-replace engine.
//!
//! Cuts `[start, end)` seconds of a file's audio to 16-bit stereo WAV bytes
//! using a throwaway libmpv with the PCM audio output, decoding as fast as
//! possible (`untimed`). It's a SEPARATE decoder from playback, so the
//! source range can be before OR after the snip and seeks don't matter.
//! Proven in tools/snip-lab (≈0.7–1.6 s for an ~8 s clip from the NAS).

use libmpv2::Mpv;
use std::time::{Duration, Instant};

/// Longest clip we'll cut (snip ≤ 5 s + two crossfades ≤ 5 s each).
pub const MAX_CLIP_SECS: f64 = 16.0;

pub fn extract_wav(path: &str, start: f64, end: f64) -> Result<Vec<u8>, String> {
    if !(end > start) || start < 0.0 || end - start > MAX_CLIP_SECS {
        return Err(format!("bad clip range {start:.3}..{end:.3}"));
    }
    if !crate::net_share::reachable(path) {
        return Err(crate::net_share::offline_message(path));
    }
    let tmp = std::env::temp_dir().join(format!(
        "fvp_clip_{}_{}.wav",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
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
            i.set_option("audio-format", "s16")?;
            i.set_option("start", format!("{start:.3}").as_str())?;
            i.set_option("end", format!("{end:.3}").as_str())?;
            i.set_option("idle", "yes")?;
            Ok(())
        })
        .map_err(|e| format!("clip libmpv init: {e:?}"))?;
        mpv.set_property("msg-level", "all=fatal").ok();
        super::mpv_command_array(mpv.ctx.as_ptr(), &["loadfile", path])?;
        // idle-active goes false while decoding, true again when done.
        let t0 = Instant::now();
        let mut started = false;
        loop {
            let idle: bool = mpv.get_property("idle-active").unwrap_or(true);
            if !idle {
                started = true;
            } else if started {
                break;
            }
            let waited = t0.elapsed();
            if !started && waited > Duration::from_secs(15) {
                let _ = std::fs::remove_file(&tmp);
                return Err("clip extraction never started (file unreadable / no audio?)".into());
            }
            if waited > Duration::from_secs(60) {
                let _ = std::fs::remove_file(&tmp);
                return Err("clip extraction timed out".into());
            }
            std::thread::sleep(Duration::from_millis(30));
        }
        // Dropping mpv here finalizes the WAV header.
    }
    let bytes = std::fs::read(&tmp).map_err(|e| format!("read clip: {e}"))?;
    let _ = std::fs::remove_file(&tmp);
    if bytes.len() <= 44 {
        return Err("clip came out empty (no audio in that range?)".into());
    }
    Ok(bytes)
}
