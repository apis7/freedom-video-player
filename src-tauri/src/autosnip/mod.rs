//! AutoSnip — subtitle-driven flag + snip generation.
//!
//! The wordlist is bundled at compile time via `include_str!`. Editing
//! `src-tauri/assets/autosnip_wordlist.md` requires a backend rebuild.
//!
//! Pipeline:
//!   1. Load wordlist (parsed once, cached for the session).
//!   2. Find a subtitle file in the video's folder (`.srt` for now).
//!   3. Parse subs.
//!   4. For each subtitle entry, scan its text against every wordlist
//!      keyword; produce a `Match` per hit.
//!   5. Frontend renders matches in a preview modal; user applies a subset.

pub mod srt;
pub mod wordlist;

use serde::Serialize;
use std::path::Path;

pub use wordlist::{Bucket, Category, SnipActionKind, WordList};

#[derive(Serialize, Clone, Debug)]
pub struct AutoSnipMatch {
    pub category: String,
    /// "flag" or one of the snip actions ("skip", "silence", "freeze", "replace").
    pub bucket: String,
    pub keyword: String,
    pub subtitle_index: usize,
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// SDH / hearing-impaired subtitles (sound cues like "[door slams]" or
/// "SINGING SLOWS", speaker labels like "WOMAN: …") — often named just
/// "3 Eng.srt", so sniff the first ~32 KB of text instead of the name.
fn looks_like_sdh(path: &Path) -> bool {
    use std::io::Read;
    let mut buf = vec![0u8; 32 * 1024];
    let n = std::fs::File::open(path)
        .and_then(|mut f| f.read(&mut buf))
        .unwrap_or(0);
    let text = String::from_utf8_lossy(&buf[..n]);
    let mut cues = 0;
    let mut dialogue_lines = 0;
    for line in text.lines() {
        let l = line.trim();
        if l.is_empty() || l.contains("-->") || l.chars().all(|c| c.is_ascii_digit()) {
            continue;
        }
        dialogue_lines += 1;
        let bracketed = (l.starts_with('[') && l.contains(']')) || (l.starts_with('(') && l.contains(')'));
        let letters: Vec<char> = l.chars().filter(|c| c.is_alphabetic()).collect();
        let all_caps = letters.len() >= 4 && letters.iter().all(|c| c.is_uppercase());
        let speaker = l
            .split_once(':')
            .is_some_and(|(who, _)| who.len() >= 2 && who.len() <= 20 && who.chars().all(|c| c.is_uppercase() || c == ' ' || c == '#' || c.is_ascii_digit()));
        if bracketed || all_caps || speaker {
            cues += 1;
        }
    }
    dialogue_lines >= 20 && cues * 100 / dialogue_lines.max(1) >= 3
}

/// Best subtitle file for a video (see `subtitle_candidates`).
pub fn find_subtitle_file(video_path: &Path) -> Option<std::path::PathBuf> {
    subtitle_candidates(video_path).into_iter().next()
}

/// Text subtitle formats FVP can parse + mpv can render.
const SUB_EXTS: &[&str] = &["srt", "ass", "ssa", "vtt"];
/// Subfolder names commonly holding a movie's subtitles.
const SUB_DIRS: &[&str] = &["subs", "subtitles", "sub", "subtitle", "srt"];

/// All plausible subtitle files for a video, best first. Looks in the
/// video's folder AND common subfolders (`Subs\`, `Subtitles\`, …) — e.g.
/// `Subs\2 Eng.srt` for a rip that ships its subs in a subfolder.
///
/// Ranking: exact/prefix name match with the video › English-tagged ›
/// not "forced" (forced = only foreign-language lines) › not SDH/HI ›
/// larger file (more complete). Image subs (.sub/.idx) are skipped —
/// they can't be read as text.
pub fn subtitle_candidates(video_path: &Path) -> Vec<std::path::PathBuf> {
    let Some(folder) = video_path.parent() else { return Vec::new() };
    if !crate::net_share::reachable(&folder.to_string_lossy()) {
        return Vec::new();
    }
    let video_stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("")
        .trim()
        .to_lowercase();

    let mut dirs = vec![folder.to_path_buf()];
    if let Ok(rd) = std::fs::read_dir(folder) {
        for e in rd.flatten() {
            let p = e.path();
            let is_sub_dir = p.is_dir()
                && p.file_name()
                    .and_then(|n| n.to_str())
                    .is_some_and(|n| SUB_DIRS.contains(&n.to_lowercase().as_str()));
            if is_sub_dir {
                dirs.push(p);
            }
        }
    }

    let mut found: Vec<(i64, std::path::PathBuf)> = Vec::new();
    for dir in dirs {
        let Ok(rd) = std::fs::read_dir(&dir) else { continue };
        for e in rd.flatten() {
            let p = e.path();
            let Some(ext) = p.extension().and_then(|x| x.to_str()) else { continue };
            if !SUB_EXTS.contains(&ext.to_lowercase().as_str()) {
                continue;
            }
            // Trimmed: "Movie (2008) .mp4" must still pair with "Movie (2008).srt".
            let stem = p.file_stem().and_then(|s| s.to_str()).unwrap_or("").trim().to_lowercase();
            let tokens: Vec<&str> = stem
                .split(|c: char| !c.is_ascii_alphanumeric())
                .filter(|t| !t.is_empty())
                .collect();
            let has = |w: &str| tokens.iter().any(|t| *t == w);
            let mut score: i64 = 0;
            if stem == video_stem || stem.starts_with(&format!("{video_stem}.")) {
                score += 1000;
            }
            if has("eng") || has("english") || has("en") {
                score += 300;
            }
            if has("forced") {
                score -= 500;
            }
            if has("sdh") || has("hi") || has("cc") || looks_like_sdh(&p) {
                score -= 50;
            }
            // Larger file → more complete (up to +100).
            let kb = std::fs::metadata(&p).map(|m| m.len() / 1024).unwrap_or(0) as i64;
            score += kb.min(100);
            found.push((score, p));
        }
    }
    found.sort_by(|a, b| b.0.cmp(&a.0).then_with(|| a.1.cmp(&b.1)));
    found.into_iter().map(|(_, p)| p).collect()
}

/// End-to-end: read external subs from disk, match against the bundled
/// wordlist for `lang_code`, return the flat list of matches. `lang_code`
/// defaults to "en" when None / unknown.
pub fn run_for_video(
    video_path: &Path,
    lang_code: Option<&str>,
) -> Result<Vec<AutoSnipMatch>, String> {
    let candidates = subtitle_candidates(video_path);
    if candidates.is_empty() {
        return Err("no subtitle file found".to_string());
    }
    // Best candidate first; one that can't be read or yields no entries
    // (e.g. an unusual format) falls through to the next.
    let mut last_err: Option<String> = None;
    let mut any_parsed = false;
    let mut subs = Vec::new();
    for path in &candidates {
        match srt::read_text_file(path).and_then(|c| srt::parse_any(&c)) {
            Ok(entries) if !entries.is_empty() => {
                subs = entries;
                break;
            }
            Ok(_) => any_parsed = true,
            Err(e) => last_err = Some(e),
        }
    }
    if subs.is_empty() && !any_parsed {
        if let Some(e) = last_err {
            return Err(e);
        }
    }
    let wl = wordlist::parse_for(lang_code.unwrap_or("en"));
    Ok(matches(&wl, &subs))
}

/// Match pre-parsed subtitle entries against the wordlist. Used by the
/// embedded-subs fallback flow where the frontend already extracted entries.
pub fn run_for_entries(
    entries: &[srt::SubtitleEntry],
    lang_code: Option<&str>,
) -> Vec<AutoSnipMatch> {
    let wl = wordlist::parse_for(lang_code.unwrap_or("en"));
    matches(&wl, entries)
}

/// Scan every subtitle entry against every keyword in the wordlist.
fn matches(wl: &WordList, subs: &[srt::SubtitleEntry]) -> Vec<AutoSnipMatch> {
    let mut out = Vec::new();
    for (idx, entry) in subs.iter().enumerate() {
        let text_lower = entry.text.to_lowercase();
        for cat in &wl.categories {
            for kw in &cat.keywords {
                if !word_matches(&text_lower, kw) {
                    continue;
                }
                let bucket = match &cat.bucket {
                    Bucket::Flag => "flag".to_string(),
                    Bucket::Snip(a) => match a {
                        SnipActionKind::Skip => "skip".to_string(),
                        SnipActionKind::Silence => "silence".to_string(),
                        SnipActionKind::Freeze => "freeze".to_string(),
                        SnipActionKind::Replace => "replace".to_string(),
                    },
                };
                out.push(AutoSnipMatch {
                    category: cat.name.clone(),
                    bucket,
                    keyword: kw.clone(),
                    subtitle_index: idx,
                    start_ms: entry.start_ms,
                    end_ms: entry.end_ms,
                    text: entry.text.clone(),
                });
            }
        }
    }
    out
}

/// Word-boundary-aware match. Single-word keywords ALWAYS match only whole
/// tokens (split on anything that isn't alphanumeric or apostrophe), so
/// short words like "ass" can't false-positive on "assess" or "assignment".
/// Multi-word phrases match as substrings (so a phrase like "in bed with"
/// catches the phrase exactly).
fn word_matches(text_lower: &str, keyword: &str) -> bool {
    let kw = keyword.to_lowercase();
    if kw.is_empty() {
        return false;
    }
    if kw.contains(char::is_whitespace) {
        return text_lower.contains(&kw);
    }
    text_lower
        .split(|c: char| !c.is_alphanumeric() && c != '\'')
        .any(|w| w == kw)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::autosnip::srt::SubtitleEntry;

    #[test]
    fn god_matches_whole_word_only() {
        for t in ["God!", "Thank God.", "oh God, no", "GOD help us"] {
            assert!(word_matches(&t.to_lowercase(), "god"), "{t}");
        }
        assert!(word_matches(&"for God's sake".to_lowercase(), "god's"));
        for t in ["my godmother", "a real godsend", "The Godfather", "a goddess", "godly", "ungodly", "Godzilla"] {
            assert!(!word_matches(&t.to_lowercase(), "god"), "{t}");
            assert!(!word_matches(&t.to_lowercase(), "god's"), "{t}");
        }
    }

    #[test]
    fn whole_word_match_only() {
        let text = "she had a passion for it".to_lowercase();
        assert!(!word_matches(&text, "ass"));
        assert!(word_matches(&text, "passion"));
    }

    #[test]
    fn short_word_does_not_false_positive_on_compound() {
        // The user-facing reason this matters: "ass" must NOT match inside
        // "assess", "assignment", "assassin", etc. Single-word matching is
        // already whole-token-only, but lock it in with a test.
        let cases = ["she assessed the room", "his assignment is due", "the assassin fled"];
        for c in cases {
            assert!(!word_matches(&c.to_lowercase(), "ass"), "false positive on {c}");
        }
        // But should still match the standalone word.
        assert!(word_matches(&"kick his ass".to_lowercase(), "ass"));
    }

    #[test]
    fn multiword_phrase_substring() {
        let text = "i had a one night stand last weekend".to_lowercase();
        assert!(word_matches(&text, "one night stand"));
        assert!(!word_matches(&text, "one night stands"));
    }

    #[test]
    fn case_insensitive() {
        assert!(word_matches(&"FUCK off".to_lowercase(), "fuck"));
    }

    #[test]
    fn matches_against_wordlist() {
        let wl = wordlist::parse(
            "## language : snip : skip\nfuck\nshit\n\n## sex : snip : silence\nnaked",
        );
        let subs = vec![
            SubtitleEntry { start_ms: 100, end_ms: 200, text: "Oh shit".to_string() },
            SubtitleEntry { start_ms: 300, end_ms: 400, text: "I was NAKED".to_string() },
            SubtitleEntry { start_ms: 500, end_ms: 600, text: "perfectly fine".to_string() },
        ];
        let m = matches(&wl, &subs);
        assert_eq!(m.len(), 2);
        assert_eq!(m[0].keyword, "shit");
        assert_eq!(m[1].keyword, "naked");
    }
}

#[cfg(test)]
mod candidate_tests {
    use super::*;
    use std::fs;

    #[test]
    fn finds_subs_in_subfolder_and_ranks() {
        let d = tempfile::tempdir().unwrap();
        let video = d.path().join("Hunt for the Wilderpeople (2016).mp4");
        fs::write(&video, b"x").unwrap();
        fs::create_dir(d.path().join("Subs")).unwrap();
        fs::write(d.path().join("Subs").join("2 Eng.srt"), vec![b'a'; 90_000]).unwrap();
        fs::write(d.path().join("Subs").join("3 Eng.srt"), vec![b'a'; 105_000]).unwrap();
        fs::write(d.path().join("Subs").join("4 Eng Forced.srt"), vec![b'a'; 2_000]).unwrap();
        fs::write(d.path().join("Subs").join("Hunt for the Wilderpeople (2016).idx"), b"x").unwrap();
        let c = subtitle_candidates(&video);
        let names: Vec<String> = c.iter().map(|p| p.file_name().unwrap().to_string_lossy().to_string()).collect();
        assert_eq!(names.len(), 3, "{names:?}"); // .idx skipped
        assert!(names[0].ends_with("Eng.srt") && !names[0].contains("Forced"), "{names:?}");
        assert_eq!(names.last().unwrap(), "4 Eng Forced.srt");
    }

    #[test]
    fn exact_name_wins() {
        let d = tempfile::tempdir().unwrap();
        let video = d.path().join("Movie.mkv");
        fs::write(&video, b"x").unwrap();
        fs::write(d.path().join("Movie.srt"), b"1").unwrap();
        fs::create_dir(d.path().join("Subs")).unwrap();
        fs::write(d.path().join("Subs").join("English.srt"), vec![b'a'; 200_000]).unwrap();
        let c = subtitle_candidates(&video);
        assert_eq!(c[0].file_name().unwrap(), "Movie.srt");
    }
}

#[cfg(test)]
mod sdh_tests {
    use super::*;
    use std::fs;

    fn srt(lines: &[&str]) -> String {
        lines
            .iter()
            .enumerate()
            .map(|(i, l)| format!("{}\n00:00:{:02},000 --> 00:00:{:02},500\n{}\n\n", i + 1, i % 60, i % 60, l))
            .collect()
    }

    #[test]
    fn regular_beats_sdh_even_if_smaller() {
        let d = tempfile::tempdir().unwrap();
        let video = d.path().join("Film (2016).mp4");
        fs::write(&video, b"x").unwrap();
        fs::create_dir(d.path().join("Subs")).unwrap();
        let normal: Vec<&str> = (0..60).map(|_| "Oh, here you are.").collect();
        let mut sdh: Vec<&str> = (0..60).map(|_| "Here I come.").collect();
        for i in (0..60).step_by(6) { sdh[i] = "WOMAN: Here I come!"; }
        for i in (3..60).step_by(9) { sdh[i] = "SINGING SLOWS"; }
        let mut big_sdh = srt(&sdh);
        big_sdh.push_str(&"x".repeat(50_000)); // larger file
        fs::write(d.path().join("Subs").join("2 Eng.srt"), srt(&normal)).unwrap();
        fs::write(d.path().join("Subs").join("3 Eng.srt"), big_sdh).unwrap();
        let c = subtitle_candidates(&video);
        assert_eq!(c[0].file_name().unwrap(), "2 Eng.srt", "{c:?}");
    }
}
