//! Tauri commands for profile + fingerprint operations.

use crate::fingerprint;
use crate::profile::format::{AgendaNotice, FreeFile, Fingerprint};
use crate::profile::{io, signing};
use std::path::{Path, PathBuf};

#[tauri::command]
pub async fn compute_fingerprint(path: String) -> Result<Fingerprint, String> {
    crate::log!("profile", "compute_fingerprint: {path}");
    let started = std::time::Instant::now();
    let result = tauri::async_runtime::spawn_blocking(move || {
        fingerprint::compute_cached(Path::new(&path))
    })
    .await
    .map_err(|e| format!("join: {e}"))?;
    match &result {
        Ok(fp) => crate::log!(
            "profile",
            "fingerprint OK in {:?} (duration_ms={}, container={}, codec={}, phash_samples={})",
            started.elapsed(),
            fp.duration_ms,
            fp.container,
            fp.codec,
            fp.phash_samples.len()
        ),
        Err(e) => crate::log!(
            "profile",
            "fingerprint FAILED in {:?}: {e}",
            started.elapsed()
        ),
    }
    result
}

#[tauri::command]
pub async fn scan_folder_for_profiles(
    video_path: String,
) -> Result<Vec<fingerprint::MatchResult>, String> {
    crate::log!("profile", "scan_folder_for_profiles for: {video_path}");
    let started = std::time::Instant::now();
    let result = tauri::async_runtime::spawn_blocking(move || {
        let path = PathBuf::from(&video_path);
        let video_fp = fingerprint::compute_cached(&path)?;
        let folder = path
            .parent()
            .ok_or_else(|| "video has no parent folder".to_string())?;
        Ok(fingerprint::scan_folder(folder, &video_fp))
    })
    .await
    .map_err(|e| format!("join: {e}"))?;
    match &result {
        Ok(matches) => {
            crate::log!(
                "profile",
                "scan complete in {:?} — {} match candidate(s)",
                started.elapsed(),
                matches.len()
            );
            for m in matches {
                crate::log!(
                    "profile",
                    "  - {} (quality={:?}, snips={}, reasons={:?})",
                    m.path,
                    m.score.quality,
                    m.profile.payload.snips.len(),
                    m.score.reasons
                );
            }
        }
        Err(e) => crate::log!(
            "profile",
            "scan FAILED in {:?}: {e}",
            started.elapsed()
        ),
    }
    result
}

/// Fast first pass of the profile scan, run the moment a video opens (the
/// full fingerprint scan above is deferred ~1.2 s to leave SMB bandwidth to
/// libmpv's initial demux, so a snip in the first seconds used to be missed —
/// benchmark finding 6). One directory listing plus reading the small `.free`
/// files; no fingerprint, no libmpv, no reads of the video itself.
///
/// Returns only the profiles that are certainly this video's:
///   - the Creator autosave `<stem>.fvp-autosave.free` (paired by name, the
///     same rule as the full scan), and
///   - any `.free` whose recorded filename AND byte size equal this file's.
///
/// Both are reported as Exact; the full scan later replaces the list.
#[tauri::command]
pub async fn quick_scan_sidecar_profiles(
    video_path: String,
) -> Result<Vec<fingerprint::MatchResult>, String> {
    let started = std::time::Instant::now();
    let result = tauri::async_runtime::spawn_blocking(move || {
        if !crate::net_share::reachable(&video_path) {
            return Ok(Vec::new());
        }
        let path = PathBuf::from(&video_path);
        let folder = path.parent().ok_or("video has no parent folder")?;
        let file_name = path
            .file_name()
            .and_then(|s| s.to_str())
            .ok_or("video has no file name")?
            .to_string();
        let stem = path
            .file_stem()
            .and_then(|s| s.to_str())
            .unwrap_or_default()
            .to_string();
        let size = std::fs::metadata(&path).map(|m| m.len()).ok();
        let entries = std::fs::read_dir(folder).map_err(|e| format!("read_dir: {e}"))?;
        let mut out = Vec::new();
        for e in entries.flatten() {
            let p = e.path();
            if p.extension().and_then(|s| s.to_str()) != Some("free") {
                continue;
            }
            let autosave = p
                .file_stem()
                .and_then(|s| s.to_str())
                .and_then(|s| s.strip_suffix(".fvp-autosave"))
                .is_some_and(|s| s == stem);
            let Ok(file) = io::load(&p) else { continue };
            let fp = &file.payload.fingerprint;
            let reason = if autosave {
                "paired by autosave filename convention (quick check)"
            } else if fp.filename == file_name && Some(fp.size_bytes) == size {
                "filename and size match (quick check; full fingerprint scan follows)"
            } else {
                continue;
            };
            out.push(fingerprint::MatchResult {
                path: p.to_string_lossy().into_owned(),
                profile: file,
                score: fingerprint::MatchScore {
                    quality: fingerprint::MatchQuality::Exact,
                    reasons: vec![reason.into()],
                },
            });
        }
        Ok(out)
    })
    .await
    .map_err(|e| format!("join: {e}"))?;
    if let Ok(found) = &result {
        crate::log!(
            "profile",
            "quick sidecar scan in {:?} — {} certain match(es)",
            started.elapsed(),
            found.len()
        );
    }
    result
}

#[tauri::command(async)]
pub fn load_profile(path: String) -> Result<FreeFile, String> {
    crate::log!("profile", "load_profile: {path}");
    let result = io::load(Path::new(&path)).map_err(|e| e.to_string());
    match &result {
        Ok(p) => crate::log!(
            "profile",
            "loaded {} (schema={}, snips={}, signed={})",
            p.payload.metadata.name,
            p.schema,
            p.payload.snips.len(),
            p.signature.is_some()
        ),
        Err(e) => crate::log!("profile", "load FAILED: {e}"),
    }
    result
}

#[tauri::command(async)]
pub fn save_profile(path: String, profile: FreeFile) -> Result<(), String> {
    crate::log!(
        "profile",
        "save_profile: {path} ({} snips, signed={})",
        profile.payload.snips.len(),
        profile.signature.is_some()
    );
    let target = Path::new(&path);
    if let Err(e) = rotate_backups_if_needed(target) {
        // Backups are a safety net — failure to rotate must not block the
        // real save. Log loudly so a broken filesystem still gets seen.
        crate::log!("profile", "backup rotation FAILED (continuing): {e}");
    }
    let r = io::save(target, &profile).map_err(|e| e.to_string());
    if let Err(e) = &r {
        crate::log!("profile", "save FAILED: {e}");
    } else {
        crate::log!("profile", "save OK");
    }
    r
}

/// Rolling daily backup rotation. Keeps up to three `.bakN` siblings of the
/// current `.free`:
///   .bak1 = most-recent previous editing day
///   .bak2 = day before that
///   .bak3 = three editing days back
///
/// On every save we check `.bak1`'s mtime: if it's on a different LOCAL
/// calendar day than today (or .bak1 doesn't exist yet but a .free does),
/// we rotate down (.bak2 → .bak3, .bak1 → .bak2) and copy the current
/// pre-save .free into .bak1. Same-day re-saves leave the backups alone —
/// so .bak1 always captures the *last save of a previous editing day*,
/// not the previous save of today.
///
/// First save of a brand-new .free: nothing exists yet, so no rotation.
fn rotate_backups_if_needed(free_path: &Path) -> Result<(), String> {
    if !free_path.exists() {
        return Ok(());
    }
    let bak1 = bak_path(free_path, 1);
    let bak2 = bak_path(free_path, 2);
    let bak3 = bak_path(free_path, 3);

    let today = chrono::Local::now().date_naive();
    let bak1_date = if bak1.exists() {
        local_date_of_file(&bak1)?
    } else {
        None
    };
    let should_rotate = match bak1_date {
        // bak1 was last touched on an earlier local day → start a new ring slot
        Some(d) => d != today,
        // .free exists but no .bak1 yet → seed the chain
        None => true,
    };
    if !should_rotate {
        return Ok(());
    }
    crate::log!(
        "profile",
        "rotating backups for {} (bak1 date={:?}, today={today})",
        free_path.display(),
        bak1_date,
    );
    if bak3.exists() {
        std::fs::remove_file(&bak3).map_err(|e| format!("remove .bak3: {e}"))?;
    }
    if bak2.exists() {
        std::fs::rename(&bak2, &bak3).map_err(|e| format!("rename .bak2→.bak3: {e}"))?;
    }
    if bak1.exists() {
        std::fs::rename(&bak1, &bak2).map_err(|e| format!("rename .bak1→.bak2: {e}"))?;
    }
    std::fs::copy(free_path, &bak1).map_err(|e| format!("copy .free→.bak1: {e}"))?;
    Ok(())
}

fn bak_path(free_path: &Path, n: u8) -> PathBuf {
    // .free → .free.bak1 / .free.bak2 / .free.bak3
    let mut s = free_path.as_os_str().to_owned();
    s.push(format!(".bak{n}"));
    PathBuf::from(s)
}

fn local_date_of_file(p: &Path) -> Result<Option<chrono::NaiveDate>, String> {
    let md = match std::fs::metadata(p) {
        Ok(m) => m,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(format!("stat {}: {e}", p.display())),
    };
    let modified = md.modified().map_err(|e| format!("mtime: {e}"))?;
    let dt: chrono::DateTime<chrono::Local> = modified.into();
    Ok(Some(dt.date_naive()))
}

#[tauri::command(async)]
pub fn verify_profile(profile: FreeFile) -> Result<bool, String> {
    match signing::verify(&profile) {
        Ok(()) => Ok(true),
        Err(signing::ProfileError::Unsigned) => Ok(false),
        Err(signing::ProfileError::VerifyFailed) => Ok(false),
        Err(e) => Err(e.to_string()),
    }
}

/// Compute the sidecar autosave-profile path for a given video file:
///   `/dir/movie.mp4` → `/dir/movie.fvp-autosave.free`
///
/// We use the `.free` extension so the profile scanner picks the autosave
/// up alongside manually-exported profiles. The `.fvp-autosave` infix
/// keeps it visually distinct from a user's "real" export (which might
/// be named `movie Family.free`, `movie Strict.free`, etc.).
///
/// The contents at this path are a full `FreeFile` JSON (same schema as
/// manually-exported profiles) so the scanner can match by fingerprint
/// and the loader can read it without a special code path.
fn draft_path_for(video_path: &str) -> Result<PathBuf, String> {
    let p = Path::new(video_path);
    let parent = p
        .parent()
        .ok_or_else(|| "video path has no parent dir".to_string())?;
    let stem = p
        .file_stem()
        .ok_or_else(|| "video path has no file name".to_string())?;
    let mut name = stem.to_owned();
    name.push(".fvp-autosave.free");
    Ok(parent.join(name))
}

/// Legacy autosave path from before `.fvp-autosave.free`. Kept ONLY so we
/// can read and migrate old drafts on file-open; never written to anymore.
fn legacy_draft_path_for(video_path: &str) -> Option<PathBuf> {
    let p = Path::new(video_path);
    let parent = p.parent()?;
    let stem = p.file_stem()?;
    let mut name = stem.to_owned();
    name.push(".fvp-draft.json");
    Some(parent.join(name))
}

/// Modified time of a file in ms since the Unix epoch, `None` if absent.
fn mtime_ms(path: &Path) -> Result<Option<u64>, String> {
    match std::fs::metadata(path) {
        Ok(m) => {
            let t = m.modified().map_err(|e| format!("mtime: {e}"))?;
            let ms = t
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0);
            Ok(Some(ms))
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(e) => Err(format!("stat draft: {e}")),
    }
}

/// Write `contents` to `target` atomically: write `<target>.fvp-tmp` in the
/// same folder, fsync it, then rename it over the target. A reader (the TV
/// gateway on the Pi, the profile scanner) never sees a half-written file.
/// The rename is retried briefly because on Windows / SMB the target can be
/// held open for a moment by a reader or the indexer.
fn write_atomic(target: &Path, contents: &[u8]) -> Result<(), String> {
    use std::io::Write;
    let mut tmp_name = target
        .file_name()
        .ok_or_else(|| "draft path has no file name".to_string())?
        .to_owned();
    tmp_name.push(".fvp-tmp");
    let tmp = target.with_file_name(tmp_name);
    let write_tmp = || -> std::io::Result<()> {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(contents)?;
        f.sync_all()
    };
    if let Err(e) = write_tmp() {
        let _ = std::fs::remove_file(&tmp);
        return Err(format!("write draft temp: {e}"));
    }
    let mut last_err = None;
    for attempt in 0..6 {
        match std::fs::rename(&tmp, target) {
            Ok(()) => return Ok(()),
            Err(e) => {
                last_err = Some(e);
                std::thread::sleep(std::time::Duration::from_millis(50 * (attempt + 1)));
            }
        }
    }
    let _ = std::fs::remove_file(&tmp);
    Err(format!(
        "replace draft: {}",
        last_err.map(|e| e.to_string()).unwrap_or_default()
    ))
}

/// Saves the Creator autosave atomically. Returns the file's new modified
/// time (ms since epoch) so the frontend can tell later whether someone
/// else (the TV gateway, another PC) has written it since.
#[tauri::command(async)]
pub fn save_draft(video_path: String, json: String) -> Result<Option<u64>, String> {
    let draft = draft_path_for(&video_path)?;
    write_atomic(&draft, json.as_bytes())?;
    mtime_ms(&draft)
}

/// Modified time (ms since epoch) of the video's autosave, `None` if there
/// is no autosave.
#[tauri::command(async)]
pub fn draft_mtime(video_path: String) -> Result<Option<u64>, String> {
    mtime_ms(&draft_path_for(&video_path)?)
}

#[tauri::command(async)]
pub fn load_draft(video_path: String) -> Result<Option<String>, String> {
    let draft = draft_path_for(&video_path)?;
    match std::fs::read_to_string(&draft) {
        Ok(s) => return Ok(Some(s)),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => return Err(format!("read draft: {e}")),
    }
    // Fallback: look for the pre-rename legacy draft at
    // `.fvp-draft.json`. Lets users carrying old drafts recover them once;
    // the frontend will re-save in the new format and orphan the old file.
    if let Some(legacy) = legacy_draft_path_for(&video_path) {
        match std::fs::read_to_string(&legacy) {
            Ok(s) => return Ok(Some(s)),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("read legacy draft: {e}")),
        }
    }
    Ok(None)
}

#[tauri::command(async)]
pub fn delete_draft(video_path: String) -> Result<(), String> {
    let draft = draft_path_for(&video_path)?;
    match std::fs::remove_file(&draft) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(format!("delete draft: {e}")),
    }
}

/// Does this path exist on disk? Used by the Export modal so we can warn
/// before overwriting an existing .free.
#[tauri::command(async)]
pub fn file_exists(path: String) -> bool {
    // Offline share: answer "no" within the 1.5 s probe instead of waiting
    // out the SMB timeout (measured 47.7 s for an unreachable host).
    if !crate::net_share::reachable(&path) {
        return false;
    }
    std::path::Path::new(&path).exists()
}

/// Is this path a directory? Used by drag-drop so we can reject folders
/// with a helpful message instead of trying (and failing) to play them.
#[tauri::command(async)]
pub fn is_directory(path: String) -> bool {
    std::path::Path::new(&path).is_dir()
}

/// Generic text-file write. Used by Save Playlist (.m3u) so we don't need to
/// pull in the @tauri-apps/plugin-fs plugin just for one writer.
#[tauri::command(async)]
pub fn write_text_file(path: String, content: String) -> Result<(), String> {
    std::fs::write(&path, content).map_err(|e| format!("write {path}: {e}"))
}

/// One Agenda Notice found in a profile next to a video.
#[derive(serde::Serialize)]
pub struct AgendaNoticeEntry {
    pub profile_path: String,
    pub profile_name: String,
    /// Profile `created` (epoch secs) — entries are oldest first.
    pub created: u64,
    /// True for the Creator's `.fvp-autosave.free` working copy.
    pub is_autosave: bool,
    pub notice: AgendaNotice,
}

/// Agenda Notices from the `.free` files beside `video_path` whose name
/// starts with the video's stem (same rule as the Library's "has profile"
/// check). No fingerprinting — just reads the tiny JSON files, so it's
/// cheap enough for the Library details panel even on a NAS. Oldest
/// first; the autosave working copy goes last.
#[tauri::command]
pub async fn agenda_notices_for_video(video_path: String) -> Result<Vec<AgendaNoticeEntry>, String> {
    tauri::async_runtime::spawn_blocking(move || {
        let video = PathBuf::from(&video_path);
        let parent = video.parent().ok_or("video has no parent folder")?;
        let stem = video
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or("video has no file name")?
            .to_lowercase();
        let entries = std::fs::read_dir(parent).map_err(|e| format!("read_dir: {e}"))?;
        let mut out = Vec::new();
        for e in entries.flatten() {
            let p = e.path();
            let is_free = p
                .extension()
                .and_then(|s| s.to_str())
                .is_some_and(|x| x.eq_ignore_ascii_case("free"));
            let Some(name) = p.file_stem().and_then(|s| s.to_str()) else { continue };
            let lower = name.to_lowercase();
            if !is_free || !lower.starts_with(&stem) {
                continue;
            }
            let Ok(file) = io::load(&p) else { continue };
            let meta = file.payload.metadata;
            let Some(notice) = meta.agenda_notice.filter(|n| !n.text.trim().is_empty()) else {
                continue;
            };
            out.push(AgendaNoticeEntry {
                profile_path: p.to_string_lossy().into_owned(),
                profile_name: meta.name,
                created: meta.created,
                is_autosave: lower.ends_with(".fvp-autosave"),
                notice,
            });
        }
        out.sort_by_key(|e| (e.is_autosave, e.created));
        Ok(out)
    })
    .await
    .map_err(|e| format!("join: {e}"))?
}
