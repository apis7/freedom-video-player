//! Audio peak waveform extraction.
//!
//! Builds a `<stem>.fvp-peaks.bin` sidecar next to the video that the Creator
//! timeline can render as a ghost background under the snip lane. Computation
//! runs in libmpv's encode mode — `--no-video --ao=null --o=<temp.wav>` — and
//! we stream-parse the resulting PCM into one peak per 10 ms. Sidecar is
//! mtime-checked so we never recompute when a fresh one exists.
//!
//! Throttled by design: peaks are a nice-to-have, not load-bearing.
//!   - The decode runs in a separate worker process (`fvp.exe
//!     --fvp-peaks-worker …`) started below-normal and switched to Windows
//!     background mode (low CPU, I/O and memory priority), with a single
//!     audio-decode thread and no video decode.
//!   - Only one build runs at a time; a request for another file pauses the
//!     current one.
//!   - Progress is kept: the peaks decoded so far are checkpointed every few
//!     seconds to a local partial file (app data, never next to the video),
//!     and a paused / interrupted build (leaving Creator on a network file,
//!     closing FVP) resumes from there instead of starting over.
//!     (Benchmark finding 5: a full rebuild took 72-93 s at ~1 core and was
//!     thrown away whenever the Creator was left early.)

use libmpv2::Mpv;
use libmpv2_sys::mpv_command;
use std::ffi::CString;
use std::io::{BufRead, Read, Seek, SeekFrom};
use std::os::raw::c_char;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter, Manager};

/// One peak per 10 ms. At 100 px / s timeline zoom this lines up roughly 1:1
/// with screen pixels; at deeper zooms multiple pixels share a peak (fine).
pub const PEAKS_PER_SECOND: u32 = 100;
/// Mono PCM sample rate libmpv resamples to before we bin into peaks. Low
/// enough that audio decode is cheap; high enough that 10 ms buckets get
/// meaningful samples (80 samples per bucket).
const SOURCE_SAMPLE_RATE: u32 = 8000;
const SAMPLES_PER_PEAK: u32 = SOURCE_SAMPLE_RATE / PEAKS_PER_SECOND;
const BYTES_PER_PEAK: u64 = SAMPLES_PER_PEAK as u64 * 2; // s16 mono
const FORMAT_MAGIC: &[u8; 4] = b"FVPP";
const FORMAT_VERSION: u8 = 1;
const HEADER_LEN: usize = 24;
/// First CLI argument that turns `fvp.exe` into a peaks worker process.
pub const WORKER_FLAG: &str = "--fvp-peaks-worker";
/// How often the job saves the peaks decoded so far.
const CHECKPOINT_EVERY: Duration = Duration::from_secs(3);

/// Single-flight gate. A new job waits here until the previous one (just
/// asked to pause) has stopped its worker and saved its partial progress.
static PEAKS_LOCK: Mutex<()> = Mutex::new(());

/// `/dir/movie.mp4` → `Some("/dir/movie.fvp-peaks.bin")`. Returns None when
/// the path has no parent or stem (rare; root paths or paths ending in `/`).
pub fn peaks_path_for(video_path: &Path) -> Option<PathBuf> {
    let parent = video_path.parent()?;
    let stem = video_path.file_stem()?;
    let mut name = stem.to_owned();
    name.push(".fvp-peaks.bin");
    Some(parent.join(name))
}

/// True when the peaks sidecar exists and is at least as new as the video.
/// Stale peaks (video re-encoded since) are treated as missing.
pub fn peaks_are_fresh(video_path: &Path, peaks_path: &Path) -> bool {
    let (Ok(vmd), Ok(pmd)) = (
        std::fs::metadata(video_path),
        std::fs::metadata(peaks_path),
    ) else {
        return false;
    };
    let (Ok(vmt), Ok(pmt)) = (vmd.modified(), pmd.modified()) else {
        return false;
    };
    pmt >= vmt
}

/// Is the video on a network share (UNC path or a mapped network drive)?
/// The Creator builds peaks for those only while playback is paused, so the
/// build never streams the movie over the network a second time while it
/// is being watched.
pub fn is_network_path(path: &str) -> bool {
    if crate::net_share::share_root(path).is_some() {
        return true;
    }
    #[cfg(windows)]
    {
        let b = path.as_bytes();
        if b.len() >= 2 && b[1] == b':' && b[0].is_ascii_alphabetic() {
            let root: Vec<u16> = format!("{}:\\", b[0] as char)
                .encode_utf16()
                .chain(std::iter::once(0))
                .collect();
            // DRIVE_REMOTE = 4
            let ty = unsafe { windows_sys::Win32::Storage::FileSystem::GetDriveTypeW(root.as_ptr()) };
            return ty == 4;
        }
    }
    false
}

#[derive(Debug, Clone)]
pub struct LoadedPeaks {
    pub peaks_per_second: u32,
    pub duration_ms: u64,
    pub peaks: Vec<u8>,
}

/// Parse the binary peaks sidecar. Format:
///   [0..4)   magic "FVPP"
///   [4]      version (1)
///   [5]      bytes_per_peak (1)
///   [6..8)   reserved
///   [8..16)  duration_ms (u64 LE)
///   [16..20) peaks_per_second (u32 LE)
///   [20..24) peak_count (u32 LE)
///   [24..)   peaks (one byte each, 0..=255)
pub fn parse_peaks(bytes: &[u8]) -> Result<LoadedPeaks, String> {
    if bytes.len() < HEADER_LEN {
        return Err(format!("peaks file too small ({} bytes)", bytes.len()));
    }
    if &bytes[0..4] != FORMAT_MAGIC {
        return Err("peaks file bad magic".into());
    }
    if bytes[4] != FORMAT_VERSION {
        return Err(format!("peaks file unknown version {}", bytes[4]));
    }
    if bytes[5] != 1 {
        return Err(format!("peaks file unsupported bytes_per_peak {}", bytes[5]));
    }
    let duration_ms = u64::from_le_bytes(bytes[8..16].try_into().unwrap());
    let peaks_per_second = u32::from_le_bytes(bytes[16..20].try_into().unwrap());
    let peak_count = u32::from_le_bytes(bytes[20..24].try_into().unwrap()) as usize;
    if bytes.len() < HEADER_LEN + peak_count {
        return Err(format!(
            "peaks file truncated: header says {peak_count} peaks but only {} bytes after header",
            bytes.len().saturating_sub(HEADER_LEN)
        ));
    }
    Ok(LoadedPeaks {
        peaks_per_second,
        duration_ms,
        peaks: bytes[HEADER_LEN..HEADER_LEN + peak_count].to_vec(),
    })
}

/* ───────────────────────── Job control (in the app) ───────────────────────── */

struct JobCtl {
    path: String,
    /// Source duration from the app (the player knows it); used for the
    /// progress percent and the truncation guard.
    duration_ms: u64,
    cancel: AtomicBool,
    finished: AtomicBool,
}

static CURRENT: Mutex<Option<Arc<JobCtl>>> = Mutex::new(None);

enum Outcome {
    Done,
    Paused(u32),
}

/// Start (or resume) the peaks build for `video_path` in the background.
/// No-op when that file's build is already running. A running build for a
/// different file is paused (its progress is kept). Emits
/// `fvp:peaks-progress` { video_path, percent }, then one of
/// `fvp:peaks-done`, `fvp:peaks-paused` { video_path, percent } or
/// `fvp:peaks-failed` { video_path, error }.
pub fn request_build(app: &AppHandle, video_path: String, duration_ms: Option<u64>) {
    sweep_stale_temp_wavs_once();
    // A file already found to have no audio track: answer at once instead
    // of starting a worker process on every Creator open.
    if let Some(key) = source_key(Path::new(&video_path)) {
        if no_audio_set().lock().unwrap_or_else(|e| e.into_inner()).contains(&(video_path.clone(), key)) {
            let _ = app.emit(
                "fvp:peaks-failed",
                serde_json::json!({ "video_path": video_path, "error": NO_AUDIO_MSG }),
            );
            return;
        }
    }
    let job = {
        let mut cur = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
        if let Some(j) = cur.as_ref() {
            if !j.finished.load(Ordering::Acquire) {
                if j.path == video_path && !j.cancel.load(Ordering::Acquire) {
                    crate::log!("peaks", "build already running for {video_path}");
                    return;
                }
                j.cancel.store(true, Ordering::Release);
            }
        }
        let job = Arc::new(JobCtl {
            path: video_path,
            duration_ms: duration_ms.unwrap_or(0),
            cancel: AtomicBool::new(false),
            finished: AtomicBool::new(false),
        });
        *cur = Some(job.clone());
        job
    };
    let app = app.clone();
    let _ = std::thread::Builder::new()
        .name("peaks-job".into())
        .spawn(move || {
            let guard = PEAKS_LOCK.lock().unwrap_or_else(|e| e.into_inner());
            let result = run_job(&app, &job);
            job.finished.store(true, Ordering::Release);
            drop(guard);
            let path = job.path.clone();
            match result {
                Ok(Outcome::Done) => {
                    let _ = app.emit("fvp:peaks-done", serde_json::json!({ "video_path": path }));
                }
                Ok(Outcome::Paused(percent)) => {
                    crate::log!("peaks", "paused at {percent}% (progress kept): {path}");
                    let _ = app.emit(
                        "fvp:peaks-paused",
                        serde_json::json!({ "video_path": path, "percent": percent }),
                    );
                }
                Err(e) => {
                    if e == NO_AUDIO_MSG {
                        if let Some(key) = source_key(Path::new(&path)) {
                            no_audio_set()
                                .lock()
                                .unwrap_or_else(|e| e.into_inner())
                                .insert((path.clone(), key));
                        }
                    }
                    crate::log!("peaks", "build FAILED for {path}: {e}");
                    let _ = app.emit(
                        "fvp:peaks-failed",
                        serde_json::json!({ "video_path": path, "error": e }),
                    );
                }
            }
        });
}

/// Error for a file without an audio track (reported by the worker as the
/// `noaudio` line). Remembered per file (path + size + mtime) for the session.
const NO_AUDIO_MSG: &str = "this file has no audio track";

type NoAudioKey = (String, (u64, u64));

fn no_audio_set() -> &'static Mutex<std::collections::HashSet<NoAudioKey>> {
    static SET: std::sync::OnceLock<Mutex<std::collections::HashSet<NoAudioKey>>> =
        std::sync::OnceLock::new();
    SET.get_or_init(|| Mutex::new(std::collections::HashSet::new()))
}

/// Temp WAVs older than this are leftovers of a crashed / killed build.
const STALE_WAV_AGE: Duration = Duration::from_secs(60 * 60);

/// Once per session: delete `fvp_peaks_*.wav` older than an hour from the
/// temp folder (a crash mid-build leaves the worker's WAV behind; they can
/// be hundreds of MB each). Runs on a background thread.
fn sweep_stale_temp_wavs_once() {
    static DONE: std::sync::Once = std::sync::Once::new();
    DONE.call_once(|| {
        let _ = std::thread::Builder::new().name("peaks-sweep".into()).spawn(|| {
            let removed = sweep_stale_temp_wavs(&std::env::temp_dir(), STALE_WAV_AGE);
            if removed > 0 {
                crate::log!("peaks", "removed {removed} stale temp WAV(s) from earlier sessions");
            }
        });
    });
}

fn sweep_stale_temp_wavs(dir: &Path, older_than: Duration) -> usize {
    let Ok(rd) = std::fs::read_dir(dir) else { return 0 };
    let now = std::time::SystemTime::now();
    let mut removed = 0;
    for e in rd.flatten() {
        let name = e.file_name();
        let name = name.to_string_lossy();
        if !(name.starts_with("fvp_peaks_") && name.ends_with(".wav")) {
            continue;
        }
        let old = e
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|t| now.duration_since(t).ok())
            .is_some_and(|age| age > older_than);
        if old && std::fs::remove_file(e.path()).is_ok() {
            removed += 1;
        }
    }
    removed
}

/// Pause the build for `video_path` if it is the running one. Its progress
/// is saved; the next `request_build` resumes from there.
pub fn request_pause(video_path: &str) {
    let cur = CURRENT.lock().unwrap_or_else(|e| e.into_inner());
    if let Some(j) = cur.as_ref() {
        if j.path == video_path && !j.finished.load(Ordering::Acquire) {
            j.cancel.store(true, Ordering::Release);
        }
    }
}

/// Peaks decoded so far for one video (local partial file).
#[derive(Default)]
struct Partial {
    duration_ms: u64,
    peaks: Vec<u8>,
}

impl Partial {
    fn percent(&self) -> u32 {
        if self.duration_ms == 0 {
            return 0;
        }
        let covered = self.peaks.len() as u64 * 1000 / PEAKS_PER_SECOND as u64;
        ((covered * 100) / self.duration_ms).min(99) as u32
    }
}

/// Identity of the source the partial belongs to (size + mtime).
fn source_key(video: &Path) -> Option<(u64, u64)> {
    let md = std::fs::metadata(video).ok()?;
    let mtime = md
        .modified()
        .ok()?
        .duration_since(std::time::UNIX_EPOCH)
        .ok()?
        .as_secs();
    Some((md.len(), mtime))
}

fn partial_path(app: &AppHandle, video: &Path) -> Option<PathBuf> {
    let dir = app.path().app_local_data_dir().ok()?.join("peaks-partial");
    let key = video.to_string_lossy().to_lowercase().replace('/', "\\");
    let hash = blake3::hash(key.as_bytes()).to_hex();
    Some(dir.join(format!("{}.part", &hash[..24])))
}

/// Partial file: "FVPQ" | ver u8 | 3 reserved | size u64 | mtime u64 |
/// duration_ms u64 | count u32 | peaks.
fn load_partial(path: &Path, key: (u64, u64)) -> Option<Partial> {
    let b = std::fs::read(path).ok()?;
    if b.len() < 40 || &b[0..4] != b"FVPQ" || b[4] != 1 {
        return None;
    }
    let size = u64::from_le_bytes(b[8..16].try_into().ok()?);
    let mtime = u64::from_le_bytes(b[16..24].try_into().ok()?);
    if (size, mtime) != key {
        return None;
    }
    let duration_ms = u64::from_le_bytes(b[24..32].try_into().ok()?);
    let count = u32::from_le_bytes(b[32..36].try_into().ok()?) as usize;
    let peaks = b.get(40..40 + count)?.to_vec();
    Some(Partial { duration_ms, peaks })
}

fn save_partial(path: &Path, key: (u64, u64), p: &Partial) {
    let mut buf = Vec::with_capacity(40 + p.peaks.len());
    buf.extend_from_slice(b"FVPQ");
    buf.extend_from_slice(&[1, 0, 0, 0]);
    buf.extend_from_slice(&key.0.to_le_bytes());
    buf.extend_from_slice(&key.1.to_le_bytes());
    buf.extend_from_slice(&p.duration_ms.to_le_bytes());
    buf.extend_from_slice(&(p.peaks.len() as u32).to_le_bytes());
    buf.extend_from_slice(&[0, 0, 0, 0]);
    buf.extend_from_slice(&p.peaks);
    if let Some(dir) = path.parent() {
        let _ = std::fs::create_dir_all(dir);
    }
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = PathBuf::from(tmp);
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, path);
    }
}

fn run_job(app: &AppHandle, job: &JobCtl) -> Result<Outcome, String> {
    let video = Path::new(&job.path);
    let Some(peaks_path) = peaks_path_for(video) else {
        return Err("video path has no parent or file stem".into());
    };
    if peaks_are_fresh(video, &peaks_path) {
        crate::log!("peaks", "cache hit: {}", peaks_path.display());
        return Ok(Outcome::Done);
    }
    let key = source_key(video).ok_or("cannot read video metadata")?;
    let part_path = partial_path(app, video).ok_or("no app data dir for partial peaks")?;
    let mut part = load_partial(&part_path, key).unwrap_or_default();
    if job.duration_ms > 0 {
        part.duration_ms = job.duration_ms;
    }
    if job.cancel.load(Ordering::Acquire) {
        return Ok(Outcome::Paused(part.percent()));
    }

    let start_s = part.peaks.len() as f64 / PEAKS_PER_SECOND as f64;
    crate::log!(
        "peaks",
        "start compute: {} → {} (resuming at {:.1}s, {}%)",
        video.display(),
        peaks_path.display(),
        start_s,
        part.percent()
    );
    let started = Instant::now();
    let emit_progress = |pct: u32| {
        let _ = app.emit(
            "fvp:peaks-progress",
            serde_json::json!({ "video_path": &job.path, "percent": pct }),
        );
    };
    emit_progress(part.percent());

    let temp_wav = std::env::temp_dir().join(format!(
        "fvp_peaks_{}_{}.wav",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let exe = std::env::current_exe().map_err(|e| format!("current_exe: {e}"))?;
    let mut cmd = std::process::Command::new(exe);
    cmd.arg(WORKER_FLAG)
        .arg(&job.path)
        .arg(&temp_wav)
        .arg(format!("{start_s:.2}"))
        .stdin(std::process::Stdio::piped())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::null())
        .env_remove("FVP_LOG_FILE");
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        const BELOW_NORMAL_PRIORITY_CLASS: u32 = 0x0000_4000;
        cmd.creation_flags(CREATE_NO_WINDOW | BELOW_NORMAL_PRIORITY_CLASS);
    }
    let mut child = cmd.spawn().map_err(|e| format!("spawn peaks worker: {e}"))?;
    // Keep the worker's stdin open: it exits when this pipe closes (FVP quit).
    let _stdin_keepalive = child.stdin.take();
    let (tx, rx) = std::sync::mpsc::channel::<String>();
    if let Some(out) = child.stdout.take() {
        std::thread::spawn(move || {
            for line in std::io::BufReader::new(out).lines().map_while(Result::ok) {
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
    }

    let mut harvester = WavHarvester::new(temp_wav.clone());
    let mut worker_err: Option<String> = None;
    let mut last_checkpoint = Instant::now();
    let mut last_pct = u32::MAX;
    let finish = |part: &Partial| {
        save_partial(&part_path, key, part);
    };
    let status = loop {
        std::thread::sleep(Duration::from_millis(250));
        for line in rx.try_iter() {
            if let Some(v) = line.strip_prefix("dur ") {
                if let Ok(ms) = v.trim().parse::<u64>() {
                    if ms > 0 && part.duration_ms == 0 {
                        part.duration_ms = ms;
                    }
                }
            } else if line.trim() == "noaudio" {
                worker_err = Some(NO_AUDIO_MSG.to_string());
            } else if let Some(v) = line.strip_prefix("err ") {
                if worker_err.as_deref() != Some(NO_AUDIO_MSG) {
                    worker_err = Some(v.to_string());
                }
            }
        }
        harvester.harvest_into(&mut part.peaks);
        if job.cancel.load(Ordering::Acquire) {
            let _ = child.kill();
            let _ = child.wait();
            harvester.harvest_into(&mut part.peaks);
            finish(&part);
            let _ = std::fs::remove_file(&temp_wav);
            return Ok(Outcome::Paused(part.percent()));
        }
        if let Ok(Some(st)) = child.try_wait() {
            break st;
        }
        if last_checkpoint.elapsed() >= CHECKPOINT_EVERY {
            last_checkpoint = Instant::now();
            finish(&part);
        }
        let pct = part.percent();
        if pct != last_pct {
            last_pct = pct;
            emit_progress(pct);
        }
    };
    // Late lines (duration, error) + the final flush of the WAV.
    std::thread::sleep(Duration::from_millis(50));
    for line in rx.try_iter() {
        if let Some(v) = line.strip_prefix("dur ") {
            if let Ok(ms) = v.trim().parse::<u64>() {
                if ms > 0 && part.duration_ms == 0 {
                    part.duration_ms = ms;
                }
            }
        } else if line.trim() == "noaudio" {
            worker_err = Some(NO_AUDIO_MSG.to_string());
        } else if let Some(v) = line.strip_prefix("err ") {
            if worker_err.as_deref() != Some(NO_AUDIO_MSG) {
                worker_err = Some(v.to_string());
            }
        }
    }
    harvester.harvest_into(&mut part.peaks);
    let _ = std::fs::remove_file(&temp_wav);
    if !status.success() {
        // Keep what we have (a NAS blip mid-build resumes next time).
        finish(&part);
        return Err(worker_err.unwrap_or_else(|| format!("peaks worker exited with {status}")));
    }

    let duration_ms = (part.peaks.len() as u64) * 1000 / (PEAKS_PER_SECOND as u64);
    // Truncation guard. If we report fewer peaks than ~90% of the source's
    // container duration, the encode bailed early — writing the sidecar in
    // that state would poison the cache (the mtime check can't tell it's
    // incomplete). Refuse, and drop the partial so the next attempt starts
    // clean rather than resuming into the same dead end.
    if part.duration_ms > 0 {
        let ratio = duration_ms as f64 / part.duration_ms as f64;
        if ratio < 0.90 {
            let _ = std::fs::remove_file(&part_path);
            return Err(format!(
                "peaks truncated: covered {duration_ms}ms but source is {}ms \
                 ({:.1}% — needs ≥90%). Refusing to write incomplete sidecar; will rebuild next time.",
                part.duration_ms,
                ratio * 100.0
            ));
        }
    }

    write_peaks_file(&peaks_path, &part.peaks, duration_ms)?;
    let _ = std::fs::remove_file(&part_path);
    crate::log!(
        "peaks",
        "done in {:?} (this run) — {} peaks ({} ms duration) → {}",
        started.elapsed(),
        part.peaks.len(),
        duration_ms,
        peaks_path.display()
    );
    Ok(Outcome::Done)
}

/// Reads complete 10 ms buckets out of the WAV the worker is still writing
/// (libmpv flushes it in chunks; the header's data size isn't final until
/// the end, so it is ignored and the file length is used instead).
struct WavHarvester {
    path: PathBuf,
    data_offset: Option<u64>,
    consumed: u64,
}

impl WavHarvester {
    fn new(path: PathBuf) -> Self {
        Self { path, data_offset: None, consumed: 0 }
    }

    fn find_data_offset(f: &mut std::fs::File) -> Option<u64> {
        let mut riff = [0u8; 12];
        f.seek(SeekFrom::Start(0)).ok()?;
        f.read_exact(&mut riff).ok()?;
        if &riff[0..4] != b"RIFF" || &riff[8..12] != b"WAVE" {
            return None;
        }
        let mut pos: u64 = 12;
        loop {
            let mut hdr = [0u8; 8];
            f.seek(SeekFrom::Start(pos)).ok()?;
            f.read_exact(&mut hdr).ok()?;
            let size = u32::from_le_bytes(hdr[4..8].try_into().ok()?) as u64;
            if &hdr[0..4] == b"data" {
                return Some(pos + 8);
            }
            pos += 8 + size + (size & 1);
            if pos > 1 << 20 {
                return None;
            }
        }
    }

    /// Append the peaks of every complete bucket written since last time.
    fn harvest_into(&mut self, peaks: &mut Vec<u8>) {
        let Ok(mut f) = std::fs::File::open(&self.path) else { return };
        if self.data_offset.is_none() {
            self.data_offset = Self::find_data_offset(&mut f);
        }
        let Some(off) = self.data_offset else { return };
        let Ok(len) = f.metadata().map(|m| m.len()) else { return };
        let avail = len.saturating_sub(off + self.consumed);
        let n = avail / BYTES_PER_PEAK;
        if n == 0 {
            return;
        }
        if f.seek(SeekFrom::Start(off + self.consumed)).is_err() {
            return;
        }
        let mut buf = vec![0u8; (n * BYTES_PER_PEAK) as usize];
        if f.read_exact(&mut buf).is_err() {
            return;
        }
        self.consumed += n * BYTES_PER_PEAK;
        for bucket in buf.chunks_exact(BYTES_PER_PEAK as usize) {
            let mut peak: u16 = 0;
            for s in bucket.chunks_exact(2) {
                // unsigned_abs returns u16, handling i16::MIN cleanly.
                let a = i16::from_le_bytes([s[0], s[1]]).unsigned_abs();
                if a > peak {
                    peak = a;
                }
            }
            // 0..=32767 → 0..=255
            peaks.push((peak >> 7).min(255) as u8);
        }
    }
}

/* ───────────────────────── Worker process ───────────────────────── */

/// Entry point of `fvp.exe --fvp-peaks-worker <video> <temp.wav> <start_s>`.
/// Decodes the audio from `start_s` to the end into `temp.wav` (s16 mono,
/// 8 kHz) and reports on stdout: `dur <ms>`, `err <msg>`.
/// Exits when stdin closes (the app quit) so it can never outlive FVP.
pub fn worker_main(args: &[String]) -> i32 {
    let (Some(input), Some(out)) = (args.first(), args.get(1)) else {
        return 2;
    };
    let start_s: f64 = args.get(2).and_then(|s| s.parse().ok()).unwrap_or(0.0);
    lower_own_priority();
    std::thread::spawn(|| {
        let mut b = [0u8; 64];
        let mut stdin = std::io::stdin();
        loop {
            match stdin.read(&mut b) {
                Ok(0) | Err(_) => std::process::exit(3),
                Ok(_) => {}
            }
        }
    });
    let say = |line: String| {
        use std::io::Write;
        let mut o = std::io::stdout().lock();
        let _ = writeln!(o, "{line}");
        let _ = o.flush();
    };
    match run_encode(input, out, start_s, &say) {
        Ok(()) => 0,
        Err(e) => {
            say(format!("err {e}"));
            1
        }
    }
}

/// Windows background mode: low CPU, I/O and memory priority for the whole
/// worker process, so the build never competes with playback.
fn lower_own_priority() {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{
            GetCurrentProcess, SetPriorityClass, PROCESS_MODE_BACKGROUND_BEGIN,
        };
        SetPriorityClass(GetCurrentProcess(), PROCESS_MODE_BACKGROUND_BEGIN);
    }
}

/// Runs libmpv in encode-mode to dump audio PCM to `temp_wav_path`,
/// starting at `start_s`. Reports the container duration (`dur <ms>`,
/// when libmpv exposes it) through `say`.
fn run_encode(
    input_path: &str,
    temp_wav_path: &str,
    start_s: f64,
    say: &dyn Fn(String),
) -> Result<(), String> {
    // Transient libmpv tuned for "quietly grind in the background":
    //   - vid=no: never touch the video stream
    //   - ad-lavc-threads=1: single-threaded audio decode (one core max)
    //   - vo=null + ao=null: no display/audio output (encode mode handles it)
    //   - of=wav + oac=pcm_s16le: write s16le mono PCM at SOURCE_SAMPLE_RATE
    //   - lavfi aresample: force the target sample rate (audio-samplerate is
    //     a no-op in encode mode; only the filter graph respects it)
    //   - start: resume point of an interrupted build
    let af = format!("lavfi=[aresample={SOURCE_SAMPLE_RATE}]");
    let start_opt = format!("{start_s:.3}");
    let mpv = Mpv::with_initializer(|init| {
        init.set_option("vo", "null")?;
        init.set_option("ao", "null")?;
        init.set_option("vid", "no")?;
        init.set_option("sid", "no")?;
        init.set_option("ad-lavc-threads", "1")?;
        init.set_option("o", temp_wav_path)?;
        init.set_option("of", "wav")?;
        init.set_option("oac", "pcm_s16le")?;
        init.set_option("ovc", "no")?;
        init.set_option("audio-channels", "mono")?;
        init.set_option("af", af.as_str())?;
        init.set_option("msg-level", "all=fatal")?;
        if start_s > 0.0 {
            init.set_option("start", start_opt.as_str())?;
        }
        Ok(())
    })
    .map_err(|e| format!("libmpv init: {e:?}"))?;

    let handle = mpv.ctx.as_ptr();
    cmd_array(handle, &["loadfile", input_path])
        .map_err(|e| format!("loadfile {input_path}: {e}"))?;

    // Completion = libmpv's END_FILE event. (The old poll loop waited for
    // `eof-reached` or for `playback-time` ≥ 95 % of `duration`, but in
    // encode mode neither property is readable — every build sat out the
    // 60 s "stall ceiling" after the decode had finished in ~10 s.)
    // 30-min hard timeout as a safety net.
    let deadline = Instant::now() + Duration::from_secs(30 * 60);
    let mut mpv = mpv;
    loop {
        if Instant::now() > deadline {
            return Err("peaks encode timed out (>30 min)".into());
        }
        let mut loaded = false;
        let mut ended: Option<u32> = None;
        match mpv.event_context_mut().wait_event(0.25) {
            Some(Ok(libmpv2::events::Event::FileLoaded)) => loaded = true,
            Some(Ok(libmpv2::events::Event::EndFile(reason))) => ended = Some(reason as u32),
            Some(Ok(libmpv2::events::Event::Shutdown)) => ended = Some(0),
            // libmpv2 hands an END_FILE that carries an error over as Err
            // (not EndFile) — previously ignored, so a failed decode sat
            // here until the 30-min timeout. -16 = NOTHING_TO_PLAY: with
            // video disabled, a file without an audio track.
            Some(Err(libmpv2::Error::Raw(-16))) => {
                say("noaudio".to_string());
                return Err(NO_AUDIO_MSG.into());
            }
            Some(Err(e)) => {
                return Err(format!("libmpv could not decode the audio ({e:?})"));
            }
            _ => {}
        }
        if loaded {
            if let Ok(dur) = mpv.get_property::<f64>("duration") {
                if dur > 0.0 {
                    say(format!("dur {}", (dur * 1000.0) as u64));
                }
            }
            // No audio track at all: say so (the app remembers it for this
            // file instead of retrying on every Creator open).
            let n: i64 = mpv.get_property("track-list/count").unwrap_or(0);
            let has_audio = (0..n).any(|i| {
                mpv.get_property::<String>(&format!("track-list/{i}/type")).unwrap_or_default() == "audio"
            });
            if !has_audio {
                say("noaudio".to_string());
                return Err(NO_AUDIO_MSG.into());
            }
        }
        if let Some(reason) = ended {
            if reason == libmpv2_sys::mpv_end_file_reason_MPV_END_FILE_REASON_ERROR {
                return Err("libmpv could not decode the audio".into());
            }
            break;
        }
    }

    // Destroying the handle finalises the WAV.
    drop(mpv);
    Ok(())
}

fn write_peaks_file(path: &Path, peaks: &[u8], duration_ms: u64) -> Result<(), String> {
    let mut buf = Vec::with_capacity(HEADER_LEN + peaks.len());
    buf.extend_from_slice(FORMAT_MAGIC);
    buf.push(FORMAT_VERSION);
    buf.push(1); // bytes_per_peak
    buf.push(0);
    buf.push(0); // reserved
    buf.extend_from_slice(&duration_ms.to_le_bytes());
    buf.extend_from_slice(&PEAKS_PER_SECOND.to_le_bytes());
    buf.extend_from_slice(&(peaks.len() as u32).to_le_bytes());
    buf.extend_from_slice(peaks);
    // Write-then-rename: a crash or network drop mid-write must not leave
    // a truncated file with a fresh mtime (it would be trusted forever).
    let mut tmp = path.as_os_str().to_owned();
    tmp.push(".tmp");
    let tmp = std::path::PathBuf::from(tmp);
    std::fs::write(&tmp, &buf).map_err(|e| format!("write peaks file: {e}"))?;
    std::fs::rename(&tmp, path).map_err(|e| {
        let _ = std::fs::remove_file(&tmp);
        format!("rename peaks file: {e}")
    })
}

fn cmd_array(handle: *mut libmpv2_sys::mpv_handle, args: &[&str]) -> Result<(), String> {
    let cstrs: Vec<CString> = args
        .iter()
        .map(|s| CString::new(*s).map_err(|e| format!("CString: {e}")))
        .collect::<Result<_, _>>()?;
    let mut ptrs: Vec<*const c_char> = cstrs.iter().map(|s| s.as_ptr()).collect();
    ptrs.push(std::ptr::null());
    let code = unsafe { mpv_command(handle, ptrs.as_ptr() as *mut _) };
    if code == 0 {
        Ok(())
    } else {
        Err(format!("mpv_command code={code}"))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn wav_header() -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(b"RIFF");
        h.extend_from_slice(&0u32.to_le_bytes());
        h.extend_from_slice(b"WAVE");
        h.extend_from_slice(b"fmt ");
        h.extend_from_slice(&16u32.to_le_bytes());
        h.extend_from_slice(&[0u8; 16]);
        h.extend_from_slice(b"data");
        h.extend_from_slice(&0u32.to_le_bytes()); // placeholder size (still writing)
        h
    }

    #[test]
    fn harvester_reads_growing_wav_in_whole_buckets() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("t.wav");
        let mut bytes = wav_header();
        // 1.5 buckets: first bucket peak 32767, second half-bucket ignored.
        for i in 0..(SAMPLES_PER_PEAK * 3 / 2) {
            let v: i16 = if i == 5 { i16::MAX } else { 100 };
            bytes.extend_from_slice(&v.to_le_bytes());
        }
        std::fs::write(&p, &bytes).unwrap();
        let mut h = WavHarvester::new(p.clone());
        let mut peaks = Vec::new();
        h.harvest_into(&mut peaks);
        assert_eq!(peaks, vec![255]);
        // Writer appends the rest of the second bucket.
        for _ in 0..(SAMPLES_PER_PEAK / 2) {
            bytes.extend_from_slice(&(-256i16).to_le_bytes());
        }
        std::fs::write(&p, &bytes).unwrap();
        h.harvest_into(&mut peaks);
        assert_eq!(peaks, vec![255, 2]);
    }

    #[test]
    fn sweep_removes_only_old_peaks_wavs() {
        let dir = tempfile::tempdir().unwrap();
        let wav = dir.path().join("fvp_peaks_1_2.wav");
        let other = dir.path().join("other.wav");
        std::fs::write(&wav, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        // Fresh file: kept.
        assert_eq!(sweep_stale_temp_wavs(dir.path(), Duration::from_secs(3600)), 0);
        assert!(wav.exists());
        // Everything counts as old with a zero age limit (after a moment).
        std::thread::sleep(Duration::from_millis(20));
        assert_eq!(sweep_stale_temp_wavs(dir.path(), Duration::from_millis(1)), 1);
        assert!(!wav.exists());
        assert!(other.exists());
    }

    #[test]
    fn partial_round_trip_checks_source_identity() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.part");
        let part = Partial { duration_ms: 60_000, peaks: vec![1, 2, 3] };
        save_partial(&p, (10, 20), &part);
        let back = load_partial(&p, (10, 20)).unwrap();
        assert_eq!(back.peaks, vec![1, 2, 3]);
        assert_eq!(back.duration_ms, 60_000);
        assert!(load_partial(&p, (11, 20)).is_none());
    }
}
