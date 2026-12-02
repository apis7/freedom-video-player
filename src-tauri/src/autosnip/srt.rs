//! Minimal SRT parser. Tolerates BOM, blank lines, CRLF, and missing
//! sequence numbers. Output is `{ start_ms, end_ms, text }` ordered by
//! start time.

use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubtitleEntry {
    pub start_ms: u64,
    pub end_ms: u64,
    pub text: String,
}

/// Read a subtitle file as text whatever its encoding: UTF-8 (with or
/// without BOM), UTF-16 LE/BE (BOM, or BOM-less detected by NUL bytes —
/// common for subs saved from Windows tools), else Windows-1252/Latin-1.
/// `fs::read_to_string` alone rejected anything that wasn't UTF-8.
pub fn read_text_file(path: &std::path::Path) -> Result<String, String> {
    let bytes = std::fs::read(path).map_err(|e| format!("read {}: {e}", path.display()))?;
    Ok(decode_text(&bytes))
}

pub fn decode_text(b: &[u8]) -> String {
    fn utf16(b: &[u8], le: bool) -> String {
        let units: Vec<u16> = b
            .chunks_exact(2)
            .map(|c| if le { u16::from_le_bytes([c[0], c[1]]) } else { u16::from_be_bytes([c[0], c[1]]) })
            .collect();
        String::from_utf16_lossy(&units)
    }
    if b.starts_with(&[0xEF, 0xBB, 0xBF]) {
        return String::from_utf8_lossy(&b[3..]).into_owned();
    }
    if b.starts_with(&[0xFF, 0xFE]) {
        return utf16(&b[2..], true);
    }
    if b.starts_with(&[0xFE, 0xFF]) {
        return utf16(&b[2..], false);
    }
    // BOM-less UTF-16: lots of NULs in odd (LE) or even (BE) positions.
    let sample = &b[..b.len().min(400)];
    let odd_nuls = sample.iter().skip(1).step_by(2).filter(|&&x| x == 0).count();
    let even_nuls = sample.iter().step_by(2).filter(|&&x| x == 0).count();
    let half = sample.len() / 2;
    if half > 8 && odd_nuls * 3 > half {
        return utf16(b, true);
    }
    if half > 8 && even_nuls * 3 > half {
        return utf16(b, false);
    }
    match std::str::from_utf8(b) {
        Ok(s) => s.to_owned(),
        // Windows-1252 ~ Latin-1 for subtitle text; never fails.
        Err(_) => b.iter().map(|&c| c as char).collect(),
    }
}

pub fn parse(input: &str) -> Result<Vec<SubtitleEntry>, String> {
    // Strip UTF-8 BOM if present.
    let s = input.trim_start_matches('\u{FEFF}');

    let lines: Vec<&str> = s.lines().collect();
    let mut entries = Vec::new();
    let mut i = 0;
    while i < lines.len() {
        // Skip blank lines.
        while i < lines.len() && lines[i].trim().is_empty() {
            i += 1;
        }
        if i >= lines.len() {
            break;
        }
        // Optional sequence number.
        let next = lines[i].trim();
        if next.parse::<u32>().is_ok() {
            i += 1;
            if i >= lines.len() {
                break;
            }
        }
        // Timestamp line: "00:00:01,500 --> 00:00:04,000"
        let ts = lines[i].trim();
        let Some((start, end)) = parse_timestamp_line(ts) else {
            // Skip malformed entry by advancing to next blank.
            while i < lines.len() && !lines[i].trim().is_empty() {
                i += 1;
            }
            continue;
        };
        i += 1;
        // Text lines until next blank.
        let mut text_lines = Vec::new();
        while i < lines.len() && !lines[i].trim().is_empty() {
            text_lines.push(lines[i].trim_end_matches('\r'));
            i += 1;
        }
        let text = text_lines.join(" ");
        let cleaned = strip_html(&text);
        if !cleaned.trim().is_empty() {
            entries.push(SubtitleEntry {
                start_ms: start,
                end_ms: end,
                text: cleaned,
            });
        }
    }
    entries.sort_by_key(|e| e.start_ms);
    Ok(entries)
}

/// Serialize entries as SRT (CRLF line endings, entries sorted by start).
/// Line breaks inside an entry's text become separate SRT text lines.
pub fn to_srt(entries: &[SubtitleEntry]) -> String {
    let mut sorted: Vec<&SubtitleEntry> = entries.iter().collect();
    sorted.sort_by_key(|e| e.start_ms);
    let mut out = String::new();
    let mut n = 0;
    for e in sorted {
        let text: Vec<&str> = e
            .text
            .lines()
            .map(|l| l.trim_end())
            .filter(|l| !l.trim().is_empty())
            .collect();
        if text.is_empty() {
            continue;
        }
        n += 1;
        out.push_str(&format!(
            "{n}\r\n{} --> {}\r\n{}\r\n\r\n",
            format_timestamp(e.start_ms),
            format_timestamp(e.end_ms.max(e.start_ms)),
            text.join("\r\n")
        ));
    }
    out
}

fn format_timestamp(ms: u64) -> String {
    format!(
        "{:02}:{:02}:{:02},{:03}",
        ms / 3_600_000,
        ms / 60_000 % 60,
        ms / 1_000 % 60,
        ms % 1_000
    )
}

fn parse_timestamp_line(line: &str) -> Option<(u64, u64)> {
    let mut parts = line.split("-->");
    let lhs = parts.next()?.trim();
    let rhs = parts.next()?.trim();
    Some((parse_timestamp(lhs)?, parse_timestamp(rhs)?))
}

/// Parses "HH:MM:SS,mmm" (SRT) or "HH:MM:SS.mmm" (VTT-ish) to milliseconds.
fn parse_timestamp(ts: &str) -> Option<u64> {
    let cleaned = ts.replace(',', ".");
    let mut hms_ms = cleaned.split('.');
    let hms = hms_ms.next()?;
    let ms_str = hms_ms.next().unwrap_or("0");
    let ms: u64 = ms_str.parse().ok()?;
    let mut bits = hms.split(':');
    let h: u64 = bits.next()?.parse().ok()?;
    let m: u64 = bits.next()?.parse().ok()?;
    let s: u64 = bits.next()?.parse().ok()?;
    Some(h * 3_600_000 + m * 60_000 + s * 1_000 + ms)
}

/// Strip common SRT formatting tags: <i>, <b>, <u>, <font ...>, {...}.
fn strip_html(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut in_tag = false;
    let mut in_brace = false;
    for ch in s.chars() {
        match ch {
            '<' => in_tag = true,
            '>' if in_tag => in_tag = false,
            '{' => in_brace = true,
            '}' if in_brace => in_brace = false,
            _ if !in_tag && !in_brace => out.push(ch),
            _ => {}
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_basic_srt() {
        let input = "1\n00:00:01,500 --> 00:00:04,000\nHello world\n\n2\n00:00:05,000 --> 00:00:06,500\nSecond line";
        let entries = parse(input).unwrap();
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].start_ms, 1500);
        assert_eq!(entries[0].end_ms, 4000);
        assert_eq!(entries[0].text, "Hello world");
        assert_eq!(entries[1].start_ms, 5000);
    }

    #[test]
    fn handles_html_tags() {
        let input = "1\n00:00:01,000 --> 00:00:02,000\n<i>tilted</i> and <b>bold</b>";
        let entries = parse(input).unwrap();
        assert_eq!(entries[0].text, "tilted and bold");
    }

    #[test]
    fn handles_bom_and_crlf() {
        let input = "\u{FEFF}1\r\n00:00:01,000 --> 00:00:02,000\r\nHi\r\n";
        let entries = parse(input).unwrap();
        assert_eq!(entries[0].text, "Hi");
    }

    #[test]
    fn to_srt_round_trips() {
        let entries = vec![
            SubtitleEntry { start_ms: 3_725_042, end_ms: 3_726_500, text: "Two\nlines".into() },
            SubtitleEntry { start_ms: 1500, end_ms: 4000, text: "First".into() },
            SubtitleEntry { start_ms: 5000, end_ms: 6000, text: "  ".into() },
        ];
        let out = to_srt(&entries);
        assert!(out.starts_with(
            "1\r\n00:00:01,500 --> 00:00:04,000\r\nFirst\r\n\r\n2\r\n01:02:05,042 --> 01:02:06,500\r\nTwo\r\nlines\r\n\r\n"
        ));
        let back = parse(&out).unwrap();
        assert_eq!(back.len(), 2);
        assert_eq!(back[1].start_ms, 3_725_042);
        assert_eq!(back[1].text, "Two lines");
    }

    #[test]
    fn skips_malformed_entries() {
        let input = "garbage\n\n2\n00:00:05,000 --> 00:00:06,500\nValid";
        let entries = parse(input).unwrap();
        assert_eq!(entries.len(), 1);
        assert_eq!(entries[0].text, "Valid");
    }
}

#[cfg(test)]
mod decode_tests {
    use super::*;

    #[test]
    fn decodes_utf16le_with_bom() {
        let text = "1\r\n00:00:01,000 --> 00:00:02,000\r\nHello\r\n";
        let mut b = vec![0xFF, 0xFE];
        for u in text.encode_utf16() {
            b.extend_from_slice(&u.to_le_bytes());
        }
        let s = decode_text(&b);
        assert_eq!(s, text);
        assert_eq!(parse(&s).unwrap().len(), 1);
    }

    #[test]
    fn decodes_latin1_fallback() {
        assert_eq!(decode_text(b"caf\xe9"), "caf\u{e9}");
    }
}
