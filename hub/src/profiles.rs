//! Pure rules for the profile Hub: id / IMDb parsing, title normalisation,
//! upload preparation (validate → verify → strip → summarise), download file
//! names and the upload rate limits. No I/O, fully unit-tested.

use std::time::{Duration, Instant};

use fvp_core::profile::{self as core, FreeFile, SnipAction};
use serde::Serialize;
use sha2::{Digest, Sha256};

use crate::error::ApiError;
use crate::ratelimit::Limiter;
use crate::wordlist;

/// The `.free` text inside the JSON upload body. The route's body limit is a
/// little above this to leave room for JSON escaping and the other fields.
pub const MAX_FREE_TEXT_BYTES: usize = 768 * 1024;
/// Request body limit for `POST /api/profiles` only (the global limit stays 16 KB).
pub const UPLOAD_BODY_LIMIT: usize = 1024 * 1024;
pub const MAX_NAME_CHARS: usize = 200;
pub const MAX_TITLE_CHARS: usize = 300;
pub const MAX_PHASH_SAMPLES: usize = 100;
pub const MAX_PHASH_HASH_LEN: usize = 64;
pub const MAX_CATEGORIES_SHOWN: usize = 50;
pub const MIN_YEAR: i32 = 1870;
pub const MAX_YEAR: i32 = 2100;

// ---------- ids ----------

/// Public ids are the database's positive bigint, written in decimal.
pub fn parse_id(s: &str) -> Option<i64> {
    if s.is_empty() || s.len() > 18 || !s.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    s.parse::<i64>().ok().filter(|&n| n > 0)
}

/// An IMDb title id (`tt` + 7–9 digits) from a bare id or anything containing
/// one, such as `https://www.imdb.com/title/tt0117500/parentalguide`.
pub fn parse_imdb_id(s: &str) -> Option<String> {
    let b = s.trim().as_bytes();
    let mut i = 0;
    while i + 1 < b.len() {
        if b[i].eq_ignore_ascii_case(&b't')
            && b[i + 1].eq_ignore_ascii_case(&b't')
            && (i == 0 || !b[i - 1].is_ascii_alphanumeric())
        {
            let digits = b[i + 2..].iter().take_while(|c| c.is_ascii_digit()).count();
            let after = b.get(i + 2 + digits);
            if (7..=9).contains(&digits) && !after.is_some_and(|c| c.is_ascii_alphanumeric()) {
                let d = std::str::from_utf8(&b[i + 2..i + 2 + digits]).ok()?;
                return Some(format!("tt{d}"));
            }
        }
        i += 1;
    }
    None
}

// ---------- titles and text ----------

/// For matching and search: lower case, letters and digits only (apostrophes
/// dropped, other punctuation becomes a space), single spaces, trimmed.
/// "Schindler's List" → "schindlers list"; "WALL·E" → "wall e".
pub fn normalize_title(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for c in s.chars().flat_map(char::to_lowercase) {
        if c.is_alphanumeric() {
            out.push(c);
        } else if matches!(c, '\'' | '’' | '‘') {
            // drop
        } else if !out.ends_with(' ') && !out.is_empty() {
            out.push(' ');
        }
    }
    out.trim_end().to_string()
}

/// For display: control characters removed, whitespace collapsed, trimmed.
pub fn clean_text(s: &str) -> String {
    s.split(|c: char| c.is_whitespace() || c.is_control())
        .filter(|w| !w.is_empty())
        .collect::<Vec<_>>()
        .join(" ")
}

/// Multi-line text (the Agenda Notice): control characters other than newlines
/// removed, line endings normalised, trimmed.
pub fn clean_multiline(s: &str) -> String {
    s.replace("\r\n", "\n")
        .chars()
        .filter(|&c| c == '\n' || !c.is_control())
        .collect::<String>()
        .trim()
        .to_string()
}

/// Escape `%`, `_` and `\` for a LIKE pattern (ESCAPE '\').
pub fn like_escape(s: &str) -> String {
    let mut o = String::with_capacity(s.len());
    for c in s.chars() {
        if matches!(c, '%' | '_' | '\\') {
            o.push('\\');
        }
        o.push(c);
    }
    o
}

// ---------- download file name ----------

/// "<movie title> - <profile name>.free", safe on Windows, macOS and Linux.
pub fn download_filename(movie_title: &str, profile_name: &str) -> String {
    fn part(s: &str) -> String {
        let s: String = s
            .chars()
            .map(|c| if c.is_control() || matches!(c, '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*') { ' ' } else { c })
            .collect();
        clean_text(&s).trim_matches(|c: char| c == '.' || c == ' ').to_string()
    }
    let (m, p) = (part(movie_title), part(profile_name));
    let mut base = match (m.is_empty(), p.is_empty()) {
        (false, false) => format!("{m} - {p}"),
        (false, true) => m,
        (true, false) => p,
        (true, true) => "profile".to_string(),
    };
    if base.chars().count() > 150 {
        base = base.chars().take(150).collect::<String>().trim_end_matches(['.', ' ']).to_string();
    }
    // Reserved device names on Windows.
    let stem_upper = base.to_ascii_uppercase();
    let reserved = ["CON", "PRN", "AUX", "NUL"].contains(&stem_upper.as_str())
        || ((stem_upper.starts_with("COM") || stem_upper.starts_with("LPT"))
            && stem_upper.len() == 4
            && stem_upper.as_bytes()[3].is_ascii_digit());
    if reserved {
        base.insert(0, '_');
    }
    format!("{base}.free")
}

/// `Content-Disposition` value: an ASCII fallback plus the UTF-8 name (RFC 6266 / 5987).
pub fn content_disposition(filename: &str) -> String {
    let ascii: String = filename
        .chars()
        .map(|c| if c.is_ascii() && !c.is_ascii_control() && c != '"' && c != '\\' { c } else { '_' })
        .collect();
    let mut enc = String::new();
    for b in filename.bytes() {
        if b.is_ascii_alphanumeric() || b"-._~".contains(&b) {
            enc.push(b as char);
        } else {
            enc.push_str(&format!("%{b:02X}"));
        }
    }
    format!("attachment; filename=\"{ascii}\"; filename*=UTF-8''{enc}")
}

// ---------- stripping and summary ----------

/// Remove the uploader's copy-specific data before storing:
/// - fingerprint `filename` → "" and `size_bytes` → 0 (duration, container,
///   codec and pHash samples are kept: they're what matching needs);
/// - `signature` and `pubkey` cleared, because the stripped payload no longer
///   matches them (the verification result is kept in the database instead);
/// - top-level `uploader` handle cleared (the Hub shows the account instead).
pub fn strip(file: &mut FreeFile) {
    file.payload.fingerprint.filename.clear();
    file.payload.fingerprint.size_bytes = 0;
    file.signature = None;
    file.pubkey = None;
    file.uploader = None;
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct CategoryStat {
    pub name: String,
    pub count: u32,
    pub ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Summary {
    pub snip_count: u32,
    /// Time skipped: the union of all Skip snips.
    pub total_cut_ms: u64,
    /// Time changed by any snip: the union of all snips.
    pub total_affected_ms: u64,
    /// Per category: snips and their summed length (a snip counts toward each of
    /// its categories). Biggest first, at most `MAX_CATEGORIES_SHOWN`.
    pub categories: Vec<CategoryStat>,
}

/// Length of the union of `[start, end)` ranges.
pub fn union_ms(mut ranges: Vec<(u64, u64)>) -> u64 {
    ranges.retain(|(s, e)| e > s);
    ranges.sort_unstable();
    let mut total = 0u64;
    let mut cur: Option<(u64, u64)> = None;
    for (s, e) in ranges {
        match cur {
            Some((cs, ce)) if s <= ce => cur = Some((cs, ce.max(e))),
            Some((cs, ce)) => {
                total += ce - cs;
                cur = Some((s, e));
            }
            None => cur = Some((s, e)),
        }
    }
    if let Some((cs, ce)) = cur {
        total += ce - cs;
    }
    total
}

pub fn summarize(file: &FreeFile) -> Summary {
    let snips = &file.payload.snips;
    let all: Vec<(u64, u64)> = snips.iter().map(|s| (s.start_ms, s.end_ms)).collect();
    let skips: Vec<(u64, u64)> = snips
        .iter()
        .filter(|s| matches!(s.action, SnipAction::Skip { .. }))
        .map(|s| (s.start_ms, s.end_ms))
        .collect();
    let mut cats: Vec<CategoryStat> = Vec::new();
    for s in snips {
        let len = s.end_ms.saturating_sub(s.start_ms);
        let mut names: Vec<String> = s.categories.iter().map(|c| clean_text(c).to_lowercase()).filter(|c| !c.is_empty()).collect();
        if names.is_empty() {
            names.push("uncategorized".into());
        }
        names.sort();
        names.dedup();
        for n in names {
            match cats.iter_mut().find(|c| c.name == n) {
                Some(c) => {
                    c.count += 1;
                    c.ms += len;
                }
                None => cats.push(CategoryStat { name: n, count: 1, ms: len }),
            }
        }
    }
    cats.sort_by(|a, b| b.ms.cmp(&a.ms).then(b.count.cmp(&a.count)).then(a.name.cmp(&b.name)));
    cats.truncate(MAX_CATEGORIES_SHOWN);
    Summary {
        snip_count: snips.len() as u32,
        total_cut_ms: union_ms(skips),
        total_affected_ms: union_ms(all),
        categories: cats,
    }
}

// ---------- upload preparation ----------

/// Optional overrides from the upload form.
#[derive(Debug, Default)]
pub struct MovieForm<'a> {
    pub imdb_id: Option<&'a str>,
    pub title: Option<&'a str>,
    pub year: Option<i32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct MovieInfo {
    pub imdb_id: Option<String>,
    pub title: String,
    pub title_norm: String,
    pub year: Option<i32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Maps {
    pub tier: String,
    pub summary: String,
}

/// Everything the database and the file store need for one upload.
#[derive(Debug, Clone)]
pub struct Prepared {
    /// The stripped, unsigned file as stored (pretty JSON).
    pub bytes: Vec<u8>,
    pub sha256: String,
    pub name: String,
    pub movie: MovieInfo,
    pub summary: Summary,
    pub maps_filtered: Option<Maps>,
    pub maps_unfiltered: Option<Maps>,
    pub agenda_notice: Option<(String, Option<String>)>,
    pub duration_ms: u64,
    pub container: String,
    pub codec: String,
    pub phash_samples: serde_json::Value,
    pub signed: bool,
    pub signer_pubkey: Option<String>,
    /// The pseudonym from the file (`metadata.author`, else the last
    /// `authorship_history` entry's handle), validated: `(display, lower)`. `None`:
    /// the file names no author; the upload uses the account's username.
    pub author: Option<(String, String)>,
    /// `payload.completed_at` (Unix seconds), when plausible.
    pub completed_at: Option<i64>,
    /// `payload.source`, cleaned, as stored in the database.
    pub source: Option<serde_json::Value>,
}

/// The pseudonym a file names: `metadata.author`, else the handle on the
/// newest `authorship_history` entry (the last save), if it has one.
pub fn file_author(file: &FreeFile) -> Option<String> {
    let clean = |s: &str| Some(clean_text(s)).filter(|s| !s.is_empty());
    file.payload
        .metadata
        .author
        .as_deref()
        .and_then(clean)
        .or_else(|| file.payload.authorship_history.last().and_then(|e| e.handle.as_deref()).and_then(clean))
}

/// `payload.source` with its text cleaned, or None when it says nothing.
pub fn clean_source(src: Option<&core::SourceDetails>) -> Option<serde_json::Value> {
    let s = src?;
    let t = |v: &Option<String>| v.as_deref().map(clean_text).filter(|v| !v.is_empty());
    let cleaned = core::SourceDetails {
        width: s.width.filter(|v| *v > 0),
        height: s.height.filter(|v| *v > 0),
        duration_ms: s.duration_ms.filter(|v| *v > 0),
        bitrate_bps: s.bitrate_bps.filter(|v| *v > 0),
        container: t(&s.container),
        video_codec: t(&s.video_codec),
        audio_codecs: s.audio_codecs.iter().map(|c| clean_text(c)).filter(|c| !c.is_empty()).collect(),
        fps: s.fps.filter(|v| v.is_finite() && *v > 0.0),
    };
    if cleaned == core::SourceDetails::default() {
        return None;
    }
    serde_json::to_value(cleaned).ok()
}

fn invalid(message: impl Into<String>) -> ApiError {
    ApiError::bad_request("invalid_profile", message)
}

fn blocked(field: &str) -> ApiError {
    ApiError::bad_request(
        "text_not_allowed",
        format!("The {field} contains a word the Hub doesn’t allow. Please change it in FVP and upload again."),
    )
}

fn tier_name(t: core::MapsTier) -> &'static str {
    match t {
        core::MapsTier::Family => "family",
        core::MapsTier::Teen => "teen",
        core::MapsTier::Adult => "adult",
        core::MapsTier::MarriedAdult => "married_adult",
        core::MapsTier::Degrading => "degrading",
    }
}

/// Parse, validate, verify, strip and summarise an uploaded `.free`, and work
/// out which movie it belongs to. Every rejection has a clear message.
pub fn prepare(free_text: &str, form: &MovieForm<'_>) -> Result<Prepared, ApiError> {
    if free_text.trim().is_empty() {
        return Err(invalid("Choose a .free profile file to upload."));
    }
    if free_text.len() > MAX_FREE_TEXT_BYTES {
        return Err(ApiError::new(
            axum::http::StatusCode::PAYLOAD_TOO_LARGE,
            "payload_too_large",
            format!("That profile is too large for the Hub (max {} KB).", MAX_FREE_TEXT_BYTES / 1024),
        ));
    }
    let mut file: FreeFile = serde_json::from_str(free_text)
        .map_err(|_| invalid("That file isn’t a valid FVP profile (.free). Save it again from FVP and retry."))?;
    if file.schema > core::SCHEMA_VERSION {
        return Err(invalid("That profile was made with a newer version of FVP than the Hub understands yet."));
    }
    if file.schema == 0 {
        return Err(invalid("That file isn’t a valid FVP profile (.free): unknown format version."));
    }
    file.validate().map_err(|e| invalid(format!("That profile didn’t pass FVP’s checks: {e}.")))?;

    // Signature: verified when present; a present but bad one means the file was altered.
    let (signed, signer_pubkey) = if file.signature.is_some() || file.pubkey.is_some() {
        core::verify(&file).map_err(|_| {
            ApiError::bad_request(
                "tampered",
                "This profile is signed, but its signature doesn’t match its contents: it was changed after signing. The Hub only accepts signed profiles whose signature checks out.",
            )
        })?;
        (true, file.pubkey.clone())
    } else {
        (false, None)
    };

    let fp = &file.payload.fingerprint;
    if fp.phash_samples.len() > MAX_PHASH_SAMPLES || fp.phash_samples.iter().any(|s| s.hash.len() > MAX_PHASH_HASH_LEN) {
        return Err(invalid("That profile’s video fingerprint has an unexpected shape."));
    }

    let meta = &file.payload.metadata;
    let name = clean_text(&meta.name);
    if name.is_empty() {
        return Err(invalid("The profile has no name. Give it one in FVP and upload again."));
    }
    if name.chars().count() > MAX_NAME_CHARS {
        return Err(invalid(format!("The profile name is too long for the Hub (max {MAX_NAME_CHARS} characters).")));
    }

    // Movie: the form wins, then the profile's own metadata.
    let imdb_id = match form.imdb_id.map(str::trim).filter(|s| !s.is_empty()) {
        Some(raw) => Some(parse_imdb_id(raw).ok_or_else(|| {
            ApiError::bad_request("invalid_imdb_id", "That isn’t an IMDb id. It looks like tt0117500, or paste the IMDb page address.")
        })?),
        None => meta
            .imdb_id
            .as_deref()
            .and_then(parse_imdb_id)
            .or_else(|| meta.imdb_url.as_deref().and_then(parse_imdb_id)),
    };
    let title = form
        .title
        .map(clean_text)
        .filter(|s| !s.is_empty())
        .or_else(|| meta.movie_title.as_deref().map(clean_text).filter(|s| !s.is_empty()))
        .ok_or_else(|| {
            ApiError::bad_request("title_required", "Which movie is this profile for? Enter the movie title.")
        })?;
    if title.chars().count() > MAX_TITLE_CHARS {
        return Err(ApiError::bad_request("invalid_title", format!("The movie title is too long (max {MAX_TITLE_CHARS} characters).")));
    }
    let title_norm = normalize_title(&title);
    if title_norm.is_empty() {
        return Err(ApiError::bad_request("invalid_title", "The movie title needs at least one letter or digit."));
    }
    let year = match form.year {
        Some(y) => Some(y),
        None => meta.movie_year.and_then(|y| i32::try_from(y).ok()),
    };
    if let Some(y) = year {
        if !(MIN_YEAR..=MAX_YEAR).contains(&y) {
            return Err(ApiError::bad_request("invalid_year", format!("The year must be between {MIN_YEAR} and {MAX_YEAR}.")));
        }
    }

    let maps = |r: &Option<core::MapsRating>| {
        r.as_ref().map(|r| Maps { tier: tier_name(r.tier).to_string(), summary: clean_text(&r.summary) })
    };
    let maps_filtered = maps(&meta.maps_filtered);
    let maps_unfiltered = maps(&meta.maps_unfiltered);
    let agenda_notice = meta.agenda_notice.as_ref().and_then(|n| {
        let text = clean_multiline(&n.text);
        let author = n.author.as_deref().map(clean_text).filter(|a| !a.is_empty());
        (!text.is_empty()).then_some((text, author))
    });
    let summary = summarize(&file);

    // Wordlist check on everything the Hub shows publicly.
    if wordlist::is_blocked(&name) {
        return Err(blocked("profile name"));
    }
    if wordlist::is_blocked(&title) {
        return Err(blocked("movie title"));
    }
    if summary.categories.iter().any(|c| wordlist::is_blocked(&c.name)) {
        return Err(blocked("list of categories"));
    }
    for m in [&maps_filtered, &maps_unfiltered].into_iter().flatten() {
        if wordlist::is_blocked(&m.summary) {
            return Err(blocked("MAPS summary"));
        }
    }
    if let Some((text, author)) = &agenda_notice {
        if wordlist::is_blocked(text) || author.as_deref().is_some_and(wordlist::is_blocked) {
            return Err(blocked("Agenda Notice"));
        }
    }

    let author = file_author(&file).map(|a| crate::validate::pseudonym(&a)).transpose()?;
    // Finished date: 2000-01-01 .. 2100-01-01, else ignored.
    let completed_at = file.payload.completed_at.and_then(|t| i64::try_from(t).ok()).filter(|t| (946_684_800..4_102_444_800).contains(t));
    let source = clean_source(file.payload.source.as_ref());

    let fp = &file.payload.fingerprint;
    let duration_ms = fp.duration_ms;
    let container = clean_text(&fp.container);
    let codec = clean_text(&fp.codec);
    let phash_samples = serde_json::to_value(&fp.phash_samples).map_err(|_| ApiError::internal())?;

    strip(&mut file);
    let bytes = serde_json::to_vec_pretty(&file).map_err(|_| ApiError::internal())?;
    let sha256 = hex::encode(Sha256::digest(&bytes));

    Ok(Prepared {
        bytes,
        sha256,
        name,
        movie: MovieInfo { imdb_id, title, title_norm, year },
        summary,
        maps_filtered,
        maps_unfiltered,
        agenda_notice,
        duration_ms,
        container,
        codec,
        phash_samples,
        signed,
        signer_pubkey,
        author,
        completed_at,
        source,
    })
}

// ---------- upload rate limits ----------

pub const HOUR: Duration = Duration::from_secs(60 * 60);
pub const DAY: Duration = Duration::from_secs(24 * 60 * 60);
pub const UPLOADS_PER_HOUR: usize = 3;
pub const UPLOADS_PER_DAY: usize = 10;
pub const UPLOADS_SITE_PER_DAY: i64 = 250;

/// 3 an hour and 10 a day, per account AND per IP (in memory). The site-wide
/// daily cap is counted from the database so it survives restarts.
pub struct UploadLimits {
    user_hour: Limiter,
    user_day: Limiter,
    ip_hour: Limiter,
    ip_day: Limiter,
}

impl Default for UploadLimits {
    fn default() -> Self {
        Self::new()
    }
}

impl UploadLimits {
    pub fn new() -> Self {
        UploadLimits {
            user_hour: Limiter::new(UPLOADS_PER_HOUR, HOUR),
            user_day: Limiter::new(UPLOADS_PER_DAY, DAY),
            ip_hour: Limiter::new(UPLOADS_PER_HOUR, HOUR),
            ip_day: Limiter::new(UPLOADS_PER_DAY, DAY),
        }
    }

    /// `Err(retry_after)` (the longest wait) if any limit is used up.
    pub fn check(&self, user: &str, ip: &str, now: Instant) -> Result<(), Duration> {
        [
            self.user_hour.check(user, now),
            self.user_day.check(user, now),
            self.ip_hour.check(ip, now),
            self.ip_day.check(ip, now),
        ]
        .into_iter()
        .filter_map(Result::err)
        .max()
        .map_or(Ok(()), Err)
    }

    /// Count one successful upload.
    pub fn record(&self, user: &str, ip: &str, now: Instant) {
        self.user_hour.record(user, now);
        self.user_day.record(user, now);
        self.ip_hour.record(ip, now);
        self.ip_day.record(ip, now);
    }

    pub fn prune(&self, now: Instant) {
        self.user_hour.prune(now);
        self.user_day.prune(now);
        self.ip_hour.prune(now);
        self.ip_day.prune(now);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use fvp_core::profile::{AgendaNotice, Fingerprint, MapsRating, MapsTier, PhashSample, Snip};

    fn sample() -> FreeFile {
        let mut f = FreeFile::new(
            Fingerprint {
                filename: "My Movie (1080p) RIP.mkv".into(),
                size_bytes: 4_200_000_000,
                container: "matroska".into(),
                codec: "hevc".into(),
                duration_ms: 7_200_000,
                phash_samples: vec![PhashSample { position: 0.05, hash: "00ff00ff00ff00ff".into() }],
            },
            "Family Friendly",
        );
        f.payload.metadata.movie_title = Some("The Movie".into());
        f.payload.metadata.movie_year = Some(1999);
        f.add_snip(Snip::new(10_000, 20_000, vec!["language".into()], SnipAction::SKIP));
        f.add_snip(Snip::new(15_000, 25_000, vec!["violence".into(), "language".into()], SnipAction::SKIP));
        f.add_snip(Snip::new(60_000, 61_000, vec![], SnipAction::Silence));
        f
    }

    fn text(f: &FreeFile) -> String {
        serde_json::to_string(f).unwrap()
    }

    #[test]
    fn ids() {
        assert_eq!(parse_id("1"), Some(1));
        assert_eq!(parse_id("123456789012345678"), Some(123456789012345678));
        for bad in ["", "0", "-1", "+1", "1.0", " 1", "abc", "1e3", "1234567890123456789", "０"] {
            assert_eq!(parse_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn imdb_ids() {
        assert_eq!(parse_imdb_id("tt0117500").as_deref(), Some("tt0117500"));
        assert_eq!(parse_imdb_id(" TT0117500 ").as_deref(), Some("tt0117500"));
        assert_eq!(parse_imdb_id("tt123456789").as_deref(), Some("tt123456789"));
        assert_eq!(parse_imdb_id("https://www.imdb.com/title/tt0117500/").as_deref(), Some("tt0117500"));
        assert_eq!(parse_imdb_id("https://m.imdb.com/title/tt0117500/parentalguide?ref_=x").as_deref(), Some("tt0117500"));
        assert_eq!(parse_imdb_id("imdb.com/title/tt10872600").as_deref(), Some("tt10872600"));
        for bad in ["", "tt123", "tt1234567890", "xtt0117500", "tt0117500x", "0117500", "https://www.imdb.com/name/nm0000123/"] {
            assert_eq!(parse_imdb_id(bad), None, "{bad}");
        }
    }

    #[test]
    fn titles() {
        assert_eq!(normalize_title("  The  Matrix "), "the matrix");
        assert_eq!(normalize_title("Schindler's List"), "schindlers list");
        assert_eq!(normalize_title("Schindler’s List"), "schindlers list");
        assert_eq!(normalize_title("WALL·E"), "wall e");
        assert_eq!(normalize_title("Spider-Man: No Way Home"), "spider man no way home");
        assert_eq!(normalize_title("AMÉLIE"), "amélie");
        assert_eq!(normalize_title("!!!"), "");
        assert_eq!(clean_text(" a \t b\u{0007}c \n"), "a b c");
        assert_eq!(clean_multiline("a\r\nb\u{0007}\n"), "a\nb");
        assert_eq!(like_escape("50%_a\\b"), "50\\%\\_a\\\\b");
    }

    #[test]
    fn filenames() {
        assert_eq!(download_filename("The Matrix", "Family Friendly"), "The Matrix - Family Friendly.free");
        assert_eq!(download_filename("Mission: Impossible", "No \"bad\" words?"), "Mission Impossible - No bad words.free");
        assert_eq!(download_filename("a/b\\c", "..x.."), "a b c - x.free");
        assert_eq!(download_filename("", ""), "profile.free");
        assert_eq!(download_filename("CON", ""), "_CON.free");
        assert_eq!(download_filename("line\nbreak", "tab\there"), "line break - tab here.free");
        let long = download_filename(&"x".repeat(400), "y");
        assert!(long.chars().count() <= 155);
        let cd = content_disposition("Amélie - Clean.free");
        assert_eq!(cd, "attachment; filename=\"Am_lie - Clean.free\"; filename*=UTF-8''Am%C3%A9lie%20-%20Clean.free");
    }

    #[test]
    fn union_of_ranges() {
        assert_eq!(union_ms(vec![]), 0);
        assert_eq!(union_ms(vec![(0, 10), (5, 15), (20, 30)]), 25);
        assert_eq!(union_ms(vec![(20, 30), (0, 10), (10, 12)]), 22);
        assert_eq!(union_ms(vec![(5, 5), (9, 3)]), 0);
    }

    #[test]
    fn summary() {
        let s = summarize(&sample());
        assert_eq!(s.snip_count, 3);
        assert_eq!(s.total_cut_ms, 15_000); // 10s–25s
        assert_eq!(s.total_affected_ms, 16_000);
        assert_eq!(
            s.categories,
            vec![
                CategoryStat { name: "language".into(), count: 2, ms: 20_000 },
                CategoryStat { name: "violence".into(), count: 1, ms: 10_000 },
                CategoryStat { name: "uncategorized".into(), count: 1, ms: 1_000 },
            ]
        );
    }

    #[test]
    fn stripping_removes_copy_specific_data_only() {
        let mut f = sample();
        f.uploader = Some("someone".into());
        f.signature = Some("sig".into());
        f.pubkey = Some("key".into());
        strip(&mut f);
        let fp = &f.payload.fingerprint;
        assert_eq!((fp.filename.as_str(), fp.size_bytes), ("", 0));
        assert_eq!((fp.container.as_str(), fp.codec.as_str(), fp.duration_ms), ("matroska", "hevc", 7_200_000));
        assert_eq!(fp.phash_samples.len(), 1);
        assert!(f.signature.is_none() && f.pubkey.is_none() && f.uploader.is_none());
        assert_eq!(f.payload.snips.len(), 3);
    }

    #[test]
    fn prepare_strips_and_stored_copy_still_loads() {
        let p = prepare(&text(&sample()), &MovieForm::default()).unwrap();
        let stored: FreeFile = serde_json::from_slice(&p.bytes).unwrap();
        stored.validate().unwrap();
        assert_eq!(stored.payload.fingerprint.filename, "");
        assert_eq!(stored.payload.fingerprint.size_bytes, 0);
        assert!(!String::from_utf8(p.bytes.clone()).unwrap().contains("RIP.mkv"));
        assert_eq!(p.sha256.len(), 64);
        assert_eq!(p.movie, MovieInfo { imdb_id: None, title: "The Movie".into(), title_norm: "the movie".into(), year: Some(1999) });
        assert!(!p.signed);
        // Same profile from another copy of the film (other filename/size) → same stored bytes.
        let mut other = sample();
        other.payload.fingerprint.filename = "x.mp4".into();
        other.payload.fingerprint.size_bytes = 1;
        other.payload.snips = sample().payload.snips; // keep ids identical
        let mut a = sample();
        a.payload.snips = other.payload.snips.clone();
        a.payload.metadata = other.payload.metadata.clone();
        assert_eq!(prepare(&text(&a), &MovieForm::default()).unwrap().sha256, prepare(&text(&other), &MovieForm::default()).unwrap().sha256);
    }

    #[test]
    fn prepare_signatures() {
        let key = core::generate_keypair();
        let mut f = sample();
        core::sign(&mut f, &key).unwrap();
        let p = prepare(&text(&f), &MovieForm::default()).unwrap();
        assert!(p.signed);
        assert_eq!(p.signer_pubkey, f.pubkey);
        let stored: FreeFile = serde_json::from_slice(&p.bytes).unwrap();
        assert!(stored.signature.is_none() && stored.pubkey.is_none());

        f.payload.snips[0].end_ms = 99_999; // tamper after signing
        assert_eq!(prepare(&text(&f), &MovieForm::default()).unwrap_err().code, "tampered");
        let mut half = sample();
        half.signature = Some("abc".into());
        assert_eq!(prepare(&text(&half), &MovieForm::default()).unwrap_err().code, "tampered");
    }

    #[test]
    fn prepare_rejects_junk() {
        let form = MovieForm::default();
        assert_eq!(prepare("", &form).unwrap_err().code, "invalid_profile");
        assert_eq!(prepare("{\"hello\":1}", &form).unwrap_err().code, "invalid_profile");
        assert_eq!(prepare("not json", &form).unwrap_err().code, "invalid_profile");
        let mut f = sample();
        f.payload.snips[0].start_ms = 30_000; // end before start
        assert_eq!(prepare(&text(&f), &form).unwrap_err().code, "invalid_profile");
        let mut f = sample();
        f.schema = 99;
        assert!(prepare(&text(&f), &form).unwrap_err().message.contains("newer"));
        let mut f = sample();
        f.payload.metadata.name = "   ".into();
        assert_eq!(prepare(&text(&f), &form).unwrap_err().code, "invalid_profile");
        let big = "x".repeat(MAX_FREE_TEXT_BYTES + 1);
        assert_eq!(prepare(&big, &form).unwrap_err().code, "payload_too_large");
    }

    #[test]
    fn prepare_movie_fields() {
        let mut f = sample();
        f.payload.metadata.movie_title = None;
        f.payload.metadata.movie_year = None;
        assert_eq!(prepare(&text(&f), &MovieForm::default()).unwrap_err().code, "title_required");

        f.payload.metadata.imdb_url = Some("https://www.imdb.com/title/tt0117500/parentalguide".into());
        let p = prepare(&text(&f), &MovieForm { title: Some(" The  Rock "), year: Some(1996), imdb_id: None }).unwrap();
        assert_eq!(p.movie.imdb_id.as_deref(), Some("tt0117500"));
        assert_eq!((p.movie.title.as_str(), p.movie.year), ("The Rock", Some(1996)));

        let p = prepare(&text(&f), &MovieForm { title: Some("X"), year: None, imdb_id: Some("https://www.imdb.com/title/tt1234567/") }).unwrap();
        assert_eq!(p.movie.imdb_id.as_deref(), Some("tt1234567"));
        assert_eq!(prepare(&text(&f), &MovieForm { title: Some("X"), year: None, imdb_id: Some("nope") }).unwrap_err().code, "invalid_imdb_id");
        assert_eq!(prepare(&text(&f), &MovieForm { title: Some("X"), year: Some(1700), imdb_id: None }).unwrap_err().code, "invalid_year");
    }

    #[test]
    fn prepare_wordlist() {
        let slur = &wordlist::bundled()[0];
        let mut f = sample();
        f.payload.metadata.name = format!("No {slur} here");
        assert_eq!(prepare(&text(&f), &MovieForm::default()).unwrap_err().code, "text_not_allowed");
        let mut f = sample();
        f.payload.metadata.agenda_notice = Some(AgendaNotice { text: format!("a {slur}"), author: None, music_start_ms: None });
        assert!(prepare(&text(&f), &MovieForm::default()).unwrap_err().message.contains("Agenda Notice"));
        let mut f = sample();
        f.payload.metadata.maps_filtered = Some(MapsRating { tier: MapsTier::Teen, summary: slur.clone() });
        assert_eq!(prepare(&text(&f), &MovieForm::default()).unwrap_err().code, "text_not_allowed");
        let mut f = sample();
        f.payload.snips[0].categories = vec![slur.clone()];
        assert_eq!(prepare(&text(&f), &MovieForm::default()).unwrap_err().code, "text_not_allowed");
        // Clean text passes and is carried through.
        let mut f = sample();
        f.payload.metadata.agenda_notice = Some(AgendaNotice { text: "This film argues…".into(), author: Some(" A. Critic ".into()), music_start_ms: None });
        f.payload.metadata.maps_filtered = Some(MapsRating { tier: MapsTier::MarriedAdult, summary: "ok".into() });
        let p = prepare(&text(&f), &MovieForm::default()).unwrap();
        assert_eq!(p.agenda_notice, Some(("This film argues…".into(), Some("A. Critic".into()))));
        assert_eq!(p.maps_filtered, Some(Maps { tier: "married_adult".into(), summary: "ok".into() }));
    }

    #[test]
    fn prepare_author_finished_and_source() {
        use fvp_core::profile::{AuthorshipEvent, AuthorshipKind, SourceDetails};
        // No author anywhere: None (the upload uses the username).
        let p = prepare(&text(&sample()), &MovieForm::default()).unwrap();
        assert_eq!((p.author.clone(), p.completed_at, p.source.clone()), (None, None, None));

        let mut f = sample();
        f.payload.authorship_history = vec![
            AuthorshipEvent { at: 1, handle: Some("old one".into()), kind: AuthorshipKind::Modified },
            AuthorshipEvent { at: 2, handle: Some(" snippy_the_happy_snipper ".into()), kind: AuthorshipKind::Modified },
        ];
        let p = prepare(&text(&f), &MovieForm::default()).unwrap();
        assert_eq!(p.author, Some(("snippy_the_happy_snipper".into(), "snippy_the_happy_snipper".into())));
        // Only the last save counts: saved last without a handle → no author.
        let mut g = f.clone();
        g.payload.authorship_history.push(AuthorshipEvent { at: 3, handle: None, kind: AuthorshipKind::Modified });
        assert_eq!(prepare(&text(&g), &MovieForm::default()).unwrap().author, None);
        // metadata.author wins over the history.
        f.payload.metadata.author = Some("Clean  Cuts".into());
        f.payload.completed_at = Some(1_764_800_000);
        f.payload.source = Some(SourceDetails { width: Some(1920), height: Some(800), video_codec: Some(" hevc ".into()), fps: Some(23.976), ..Default::default() });
        let p = prepare(&text(&f), &MovieForm::default()).unwrap();
        assert_eq!(p.author, Some(("Clean Cuts".into(), "clean cuts".into())));
        assert_eq!(p.completed_at, Some(1_764_800_000));
        let src = p.source.unwrap();
        assert_eq!(src["video_codec"], "hevc");
        assert_eq!(src["width"], 1920);
        assert!(src.get("container").is_none());
        // The stored file keeps both.
        let stored: FreeFile = serde_json::from_slice(&p.bytes).unwrap();
        assert_eq!(stored.payload.metadata.author.as_deref(), Some("Clean  Cuts"));
        assert!(stored.payload.source.is_some());
        // A bad pseudonym is refused with a clear message.
        f.payload.metadata.author = Some("x!".into());
        assert_eq!(prepare(&text(&f), &MovieForm::default()).unwrap_err().code, "invalid_pseudonym");
        // Implausible finished dates are ignored; empty source is dropped.
        f.payload.metadata.author = None;
        f.payload.completed_at = Some(5);
        f.payload.source = Some(SourceDetails::default());
        let p = prepare(&text(&f), &MovieForm::default()).unwrap();
        assert_eq!((p.completed_at, p.source), (None, None));
    }

    #[test]
    fn upload_limits() {
        let l = UploadLimits::new();
        let t0 = Instant::now();
        for i in 0..3 {
            assert!(l.check("u1", "ip1", t0 + Duration::from_secs(i)).is_ok());
            l.record("u1", "ip1", t0 + Duration::from_secs(i));
        }
        // 4th in the hour: blocked for the account, and for the IP even as another account.
        assert!(l.check("u1", "ip2", t0 + Duration::from_secs(10)).is_err());
        assert!(l.check("u2", "ip1", t0 + Duration::from_secs(10)).is_err());
        assert!(l.check("u2", "ip2", t0 + Duration::from_secs(10)).is_ok());
        // After an hour: allowed again, until 10 in the day.
        let mut t = t0 + HOUR;
        for _ in 0..7 {
            if l.check("u1", "ip1", t).is_err() {
                t += HOUR;
            }
            assert!(l.check("u1", "ip1", t).is_ok());
            l.record("u1", "ip1", t);
        }
        let wait = l.check("u1", "ipX", t + HOUR).unwrap_err();
        assert!(wait > HOUR, "daily cap reports the longer wait");
        assert!(l.check("u1", "ip1", t0 + DAY + HOUR * 4).is_ok());
    }
}
