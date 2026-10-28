//! Stereoscopic 3D (side-by-side / over-under) detection + playback.
//!
//! Detection has three layers, cheapest first:
//!   1. Filename / folder markers ("3D", "SBS", "HSBS", "OU", "TAB", …).
//!   2. Container metadata — libmpv's `video-params/stereo-in`, when the
//!      linked libmpv/FFmpeg exposes it (best-effort; absent on many
//!      builds and on most MP4s).
//!   3. Picture check — sample a few frames and measure how alike the
//!      left/right (or top/bottom) halves are. A stereo frame's two halves
//!      are the same shot from two eyes, so they correlate very highly.
//!
//! Playback uses FFmpeg's `stereo3d` filter through mpv's `vf` chain.

use image::imageops::FilterType;
use libmpv2::Mpv;
use serde::Serialize;
use std::path::Path;
use std::thread;
use std::time::{Duration, Instant};

/// Frame layout of a stereo file. Serialized as snake_case strings
/// ("sbs_half", …, "none") — same values stored in the library DB.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Layout {
    SbsHalf,
    SbsFull,
    OuHalf,
    OuFull,
    None,
}

impl Layout {
    pub fn as_str(self) -> &'static str {
        match self {
            Layout::SbsHalf => "sbs_half",
            Layout::SbsFull => "sbs_full",
            Layout::OuHalf => "ou_half",
            Layout::OuFull => "ou_full",
            Layout::None => "none",
        }
    }
    pub fn parse(s: &str) -> Option<Layout> {
        Some(match s {
            "sbs_half" => Layout::SbsHalf,
            "sbs_full" => Layout::SbsFull,
            "ou_half" => Layout::OuHalf,
            "ou_full" => Layout::OuFull,
            "none" => Layout::None,
            _ => return None,
        })
    }
    pub fn is_3d(self) -> bool {
        self != Layout::None
    }
    /// FFmpeg stereo3d input-format token.
    fn ffmpeg_in(self) -> Option<&'static str> {
        match self {
            Layout::SbsHalf => Some("sbs2l"),
            Layout::SbsFull => Some("sbsl"),
            Layout::OuHalf => Some("ab2l"),
            Layout::OuFull => Some("abl"),
            Layout::None => None,
        }
    }
}

/// What the filename says.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum NameHint {
    Sbs { full: bool },
    Ou { full: bool },
    /// "3D" without a layout — probably stereo, layout unknown.
    Generic3d,
}

#[derive(Debug, Clone, Serialize)]
pub struct Detection {
    pub layout: Layout,
    /// "filename" | "metadata" | "picture" | "filename+picture" |
    /// "default" (generic 3D name, picture inconclusive → assumed SBS).
    pub source: String,
}

/// Lower-cased alphanumeric tokens of a string.
fn tokens(s: &str) -> Vec<String> {
    s.to_lowercase()
        .split(|c: char| !c.is_ascii_alphanumeric())
        .filter(|t| !t.is_empty())
        .map(|t| t.to_string())
        .collect()
}

fn name_hint(path: &Path) -> Option<NameHint> {
    let stem = path.file_stem().map(|s| s.to_string_lossy().to_string()).unwrap_or_default();
    let t = tokens(&stem);
    let has = |w: &str| t.iter().any(|x| x == w);
    let joined = t.join(" ");
    // Explicit layouts first.
    if has("fsbs") || joined.contains("full sbs") {
        return Some(NameHint::Sbs { full: true });
    }
    if has("sbs") || has("hsbs") || has("halfsbs") || joined.contains("side by side") {
        return Some(NameHint::Sbs { full: false });
    }
    if has("fou") || has("ftab") || joined.contains("full ou") {
        return Some(NameHint::Ou { full: true });
    }
    if has("ou") || has("hou") || has("tab") || has("htab") || has("halfou")
        || joined.contains("over under") || joined.contains("top bottom")
        || joined.contains("top and bottom")
    {
        return Some(NameHint::Ou { full: false });
    }
    if has("3d") {
        return Some(NameHint::Generic3d);
    }
    // Folder names: "3D MOVIES\Avatar [3D]\Avatar.mp4".
    if let Some(parent) = path.parent() {
        for seg in parent.components().rev().take(2) {
            let st = tokens(&seg.as_os_str().to_string_lossy());
            if st.iter().any(|x| x == "3d" || x == "sbs" || x == "hsbs") {
                return Some(NameHint::Generic3d);
            }
        }
    }
    None
}

/// Half vs full from the frame's own dimensions: full-width SBS frames are
/// extra wide (3840x1080 = 3.56:1), full-height OU frames are tall-ish.
fn resolve_half_full(is_sbs: bool, w: i64, h: i64) -> Layout {
    if w <= 0 || h <= 0 {
        return if is_sbs { Layout::SbsHalf } else { Layout::OuHalf };
    }
    let ar = w as f64 / h as f64;
    if is_sbs {
        if ar >= 3.0 { Layout::SbsFull } else { Layout::SbsHalf }
    } else if ar <= 1.2 {
        Layout::OuFull
    } else {
        Layout::OuHalf
    }
}

fn layout_from_stereo_in(s: &str) -> Option<Layout> {
    let s = s.to_lowercase();
    Some(match s.as_str() {
        "sbs2l" | "sbs2r" => Layout::SbsHalf,
        "sbsl" | "sbsr" => Layout::SbsFull,
        "ab2l" | "ab2r" | "tb2l" | "tb2r" => Layout::OuHalf,
        "abl" | "abr" | "tbl" | "tbr" => Layout::OuFull,
        _ => return None,
    })
}

/// Pearson correlation of two equal-length luma slices.
fn corr(a: &[f32], b: &[f32]) -> f32 {
    let n = a.len().min(b.len());
    if n < 16 {
        return 0.0;
    }
    let (ma, mb) = (
        a[..n].iter().sum::<f32>() / n as f32,
        b[..n].iter().sum::<f32>() / n as f32,
    );
    let (mut num, mut da, mut db) = (0f32, 0f32, 0f32);
    for i in 0..n {
        let (x, y) = (a[i] - ma, b[i] - mb);
        num += x * y;
        da += x * x;
        db += y * y;
    }
    if da <= 1e-3 || db <= 1e-3 {
        return 0.0;
    }
    num / (da.sqrt() * db.sqrt())
}

const W: usize = 128;
const H: usize = 72;

/// Extract a sub-rectangle of the small luma image as a flat Vec.
fn region(px: &[f32], x0: usize, y0: usize, w: usize, h: usize) -> Vec<f32> {
    let mut out = Vec::with_capacity(w * h);
    for y in y0..y0 + h {
        out.extend_from_slice(&px[y * W + x0..y * W + x0 + w]);
    }
    out
}

/// Per-frame verdict from a decoded screenshot. Returns None when the
/// frame is too dark/flat to judge (fades, black frames).
fn frame_verdict(img: &image::DynamicImage) -> Option<Layout> {
    let small = img.resize_exact(W as u32, H as u32, FilterType::Triangle).to_luma8();
    let px: Vec<f32> = small.into_raw().into_iter().map(|v| v as f32).collect();

    // Overall contrast check.
    let mean = px.iter().sum::<f32>() / px.len() as f32;
    let var = px.iter().map(|v| (v - mean) * (v - mean)).sum::<f32>() / px.len() as f32;
    if var.sqrt() < 12.0 {
        return None;
    }
    // Trim letterbox rows (near-black full-width bars) so identical black
    // bars don't make an ordinary 2D frame look "symmetrical".
    let row_mean = |y: usize| px[y * W..(y + 1) * W].iter().sum::<f32>() / W as f32;
    let mut top = 0;
    while top < H / 3 && row_mean(top) < 20.0 {
        top += 1;
    }
    let mut bot = H;
    while bot > H * 2 / 3 && row_mean(bot - 1) < 20.0 {
        bot -= 1;
    }
    let rows = bot - top;
    if rows < H / 3 {
        return None;
    }

    // Left vs right halves, allowing ±3 px horizontal parallax.
    let half = W / 2;
    let margin = 3;
    let left = region(&px, margin, top, half - 2 * margin, rows);
    let mut lr = f32::MIN;
    for dx in 0..=2 * margin {
        let right = region(&px, half + dx, top, half - 2 * margin, rows);
        lr = lr.max(corr(&left, &right));
    }

    // Top vs bottom halves of the (untrimmed) frame — an OU frame stacks
    // the eyes, so letterbox trimming would cut into the stacked images.
    let hh = H / 2;
    let topr = region(&px, margin, 0, W - 2 * margin, hh);
    let mut tb = f32::MIN;
    for dx in 0..=2 * margin {
        let botr = region(&px, dx, hh, W - 2 * margin, hh);
        tb = tb.max(corr(&topr, &botr));
    }

    const STRONG: f32 = 0.80;
    const LEAD: f32 = 0.08;
    if lr >= STRONG && lr > tb + LEAD {
        Some(Layout::SbsHalf) // half/full resolved later from dimensions
    } else if tb >= STRONG && tb > lr + LEAD {
        Some(Layout::OuHalf)
    } else {
        Some(Layout::None)
    }
}

/// Majority vote over frame verdicts. Needs ≥3 usable frames and a 2/3
/// majority; otherwise inconclusive (None).
fn vote(verdicts: &[Layout]) -> Option<Layout> {
    if verdicts.len() < 3 {
        return None;
    }
    for cand in [Layout::SbsHalf, Layout::OuHalf, Layout::None] {
        let n = verdicts.iter().filter(|v| **v == cand).count();
        if n * 3 >= verdicts.len() * 2 {
            return Some(cand);
        }
    }
    None
}

const LOAD_TIMEOUT: Duration = Duration::from_secs(10);
const SAMPLE_POSITIONS: &[f64] = &[0.15, 0.30, 0.45, 0.60, 0.75];

/// Open the file in a throwaway libmpv (no audio/video output), read the
/// stereo metadata if any, and run the picture check. Returns
/// (metadata layout, picture layout, width, height).
fn probe(path: &Path) -> Result<(Option<Layout>, Option<Layout>, i64, i64), String> {
    let path_str = path.to_str().ok_or("path is not valid utf-8")?;
    let mpv = Mpv::with_initializer(|init| {
        init.set_option("vo", "null")?;
        init.set_option("ao", "null")?;
        init.set_option("pause", true)?;
        Ok(())
    })
    .map_err(|e| format!("libmpv init: {e:?}"))?;
    mpv.set_property("msg-level", "all=fatal").ok();
    let handle = mpv.ctx.as_ptr();
    crate::playback::mpv_command_array(handle, &["loadfile", path_str])?;

    // Wait for BOTH the duration and the video dimensions — on a cold SMB
    // open the duration can arrive well before the video track is ready,
    // and screenshots taken then fail silently.
    let deadline = Instant::now() + LOAD_TIMEOUT;
    let (mut duration, mut w, mut h) = (0.0f64, 0i64, 0i64);
    while Instant::now() < deadline {
        duration = mpv.get_property::<f64>("duration").unwrap_or(0.0);
        w = mpv.get_property::<i64>("width").unwrap_or(0);
        h = mpv.get_property::<i64>("height").unwrap_or(0);
        if duration > 0.0 && w > 0 && h > 0 {
            break;
        }
        thread::sleep(Duration::from_millis(50));
    }
    let meta = mpv
        .get_property::<String>("video-params/stereo-in")
        .ok()
        .and_then(|s| layout_from_stereo_in(&s));

    let mut verdicts = Vec::new();
    if duration > 5.0 {
        let tmp = std::env::temp_dir().join(format!(
            "fvp_stereo_{}_{}.jpg",
            std::process::id(),
            thread_id_u64()
        ));
        let tmp_s = tmp.to_string_lossy().to_string();
        for &pct in SAMPLE_POSITIONS {
            let pos = (duration * pct).to_string();
            if crate::playback::mpv_command_array(handle, &["seek", &pos, "absolute"]).is_err() {
                continue;
            }
            // Screenshot can fail while the seek is still decoding (slow
            // NAS) — retry a few times before giving up on this sample.
            let mut shot = false;
            for _ in 0..4 {
                thread::sleep(Duration::from_millis(150));
                if crate::playback::mpv_command_array(
                    handle,
                    &["screenshot-to-file", &tmp_s, "video"],
                )
                .is_ok()
                {
                    shot = true;
                    break;
                }
            }
            if !shot {
                continue;
            }
            if let Ok(img) = image::open(&tmp) {
                if let Some(v) = frame_verdict(&img) {
                    verdicts.push(v);
                }
            }
        }
        let _ = std::fs::remove_file(&tmp);
    }
    Ok((meta, vote(&verdicts), w, h))
}

fn thread_id_u64() -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    thread::current().id().hash(&mut h);
    h.finish()
}

/// Full three-layer detection. Blocking (opens the file, seeks) — call
/// from a background thread / spawn_blocking.
pub fn detect(path: &Path) -> Detection {
    let hint = name_hint(path);
    let probed = probe(path);
    let (meta, pic, w, h) = match &probed {
        Ok(v) => *v,
        Err(e) => {
            crate::log!("stereo", "probe failed for {}: {e}", path.display());
            (None, None, 0, 0)
        }
    };
    let pic_resolved = pic.map(|p| match p {
        Layout::SbsHalf => resolve_half_full(true, w, h),
        Layout::OuHalf => resolve_half_full(false, w, h),
        other => other,
    });
    let det = |layout: Layout, source: &str| Detection { layout, source: source.into() };

    let result = if let Some(m) = meta {
        det(m, "metadata")
    } else {
        match hint {
            Some(NameHint::Sbs { full }) => det(
                if full { Layout::SbsFull } else { resolve_half_full(true, w, h) },
                "filename",
            ),
            Some(NameHint::Ou { full }) => det(
                if full { Layout::OuFull } else { resolve_half_full(false, w, h) },
                "filename",
            ),
            Some(NameHint::Generic3d) => match pic_resolved {
                Some(Layout::None) => det(Layout::None, "picture"),
                Some(l) => det(l, "filename+picture"),
                // "3D" in the name but the picture check couldn't decide —
                // half-SBS is by far the most common 3D file layout.
                None => det(resolve_half_full(true, w, h), "default"),
            },
            None => match pic_resolved {
                Some(l) => det(l, "picture"),
                None => det(Layout::None, "default"),
            },
        }
    };
    crate::log!(
        "stereo",
        "detect {}: name={hint:?} meta={meta:?} picture={pic:?} {w}x{h} → {} ({})",
        path.file_name().map(|s| s.to_string_lossy()).unwrap_or_default(),
        result.layout.as_str(),
        result.source
    );
    result
}

/// Viewing modes for a stereo file.
pub fn vf_for(layout: Layout, mode: &str) -> Option<String> {
    let input = layout.ffmpeg_in()?;
    let out = match mode {
        "anaglyph" => "arcd",  // red/cyan, Dubois colour-optimised
        "2d" => "ml",          // left eye only, aspect restored
        "interleaved" => "irl", // row-interleaved for passive 3D monitors
        _ => return None,       // "passthrough" / "off": no filter
    };
    Some(format!("lavfi=[stereo3d={input}:{out}]"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    fn hint(p: &str) -> Option<NameHint> {
        name_hint(&PathBuf::from(p))
    }

    #[test]
    fn filename_hints() {
        assert_eq!(hint(r"\\N\3D MOVIES\Avatar [3D]\Avatar 3d (2009).mp4"), Some(NameHint::Generic3d));
        assert_eq!(hint(r"C:\m\Movie.2010.1080p.HSBS.mkv"), Some(NameHint::Sbs { full: false }));
        assert_eq!(hint(r"C:\m\Movie.2010.H-SBS.mkv"), Some(NameHint::Sbs { full: false }));
        assert_eq!(hint(r"C:\m\Movie.2010.Half-OU.mkv"), Some(NameHint::Ou { full: false }));
        assert_eq!(hint(r"C:\m\Movie (2010) [3D] [TAB].mkv"), Some(NameHint::Ou { full: false }));
        assert_eq!(hint(r"C:\m\Movie.FSBS.mkv"), Some(NameHint::Sbs { full: true }));
        assert_eq!(hint(r"C:\m\Frozen 2013 .mp4"), None);
        // "Toy Story 3" must not read as 3D.
        assert_eq!(hint(r"C:\m\Toy Story 3 (2010).mkv"), None);
    }

    #[test]
    fn half_full_from_dims() {
        assert_eq!(resolve_half_full(true, 1920, 1080), Layout::SbsHalf);
        assert_eq!(resolve_half_full(true, 3840, 1080), Layout::SbsFull);
        assert_eq!(resolve_half_full(false, 1920, 1080), Layout::OuHalf);
        assert_eq!(resolve_half_full(false, 1920, 2160), Layout::OuFull);
    }

    /// Synthetic scene: smooth, non-repeating shapes (like real footage at
    /// thumbnail scale). `shift` = horizontal parallax in pixels.
    fn eye(w: u32, h: u32, shift: i32) -> image::GrayImage {
        image::GrayImage::from_fn(w, h, |x, y| {
            let (xf, yf) = ((x as i32 + shift) as f32, y as f32);
            let v = 128.0
                + 50.0 * (xf / 90.0).sin() * (yf / 140.0).cos()
                + 40.0 * ((xf * xf) / 400_000.0 + yf / 200.0).sin()
                + 25.0 * ((xf + 2.0 * yf) / 230.0).cos();
            image::Luma([v.clamp(0.0, 255.0) as u8])
        })
    }

    #[test]
    fn picture_check_sbs_vs_2d() {
        // SBS: two near-identical eyes side by side.
        let (w, h) = (960u32, 1080u32);
        let mut sbs = image::GrayImage::new(w * 2, h);
        image::imageops::overlay(&mut sbs, &eye(w, h, 0), 0, 0);
        image::imageops::overlay(&mut sbs, &eye(w, h, 6), w as i64, 0);
        let v = frame_verdict(&image::DynamicImage::ImageLuma8(sbs));
        assert_eq!(v, Some(Layout::SbsHalf));

        // Ordinary 2D frame: one continuous texture across the width.
        let flat = eye(w * 2, h, 0);
        let mut grad = flat.clone();
        for (x, _y, p) in grad.enumerate_pixels_mut() {
            p.0[0] = p.0[0].saturating_add((x / 8) as u8);
        }
        let v2 = frame_verdict(&image::DynamicImage::ImageLuma8(grad));
        assert_ne!(v2, Some(Layout::SbsHalf));
    }

    /// Manual check against real files:
    ///   FVP_STEREO_FILES="a.mp4|b.mkv" cargo test --lib real_files -- --ignored --nocapture
    /// Prints the picture-check verdict with filename hints IGNORED, so
    /// the picture layer is evaluated on its own.
    #[test]
    #[ignore]
    fn real_files() {
        let list = std::env::var("FVP_STEREO_FILES").unwrap_or_default();
        for f in list.split('|').filter(|s| !s.is_empty()) {
            let p = PathBuf::from(f);
            let t = Instant::now();
            match probe(&p) {
                Ok((meta, pic, w, h)) => println!(
                    "{:?} {w}x{h} meta={meta:?} picture={pic:?} ({:?}) — full detect: {:?}",
                    p.file_name().unwrap(),
                    t.elapsed(),
                    detect(&p).layout
                ),
                Err(e) => println!("{f}: probe error {e}"),
            }
        }
    }

    #[test]
    fn vf_strings() {
        assert_eq!(vf_for(Layout::SbsHalf, "anaglyph").as_deref(), Some("lavfi=[stereo3d=sbs2l:arcd]"));
        assert_eq!(vf_for(Layout::OuHalf, "2d").as_deref(), Some("lavfi=[stereo3d=ab2l:ml]"));
        assert_eq!(vf_for(Layout::SbsHalf, "passthrough"), None);
        assert_eq!(vf_for(Layout::None, "anaglyph"), None);
    }
}
