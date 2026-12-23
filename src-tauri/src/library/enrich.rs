//! TMDb metadata enrichment worker.
//!
//! Runs on its own background thread (separate from the indexer's worker
//! so a slow TMDb response can't slow disk scans). Picks up identity
//! ids one at a time, searches TMDb by parsed title+year, applies the
//! top match to the identity row, and caches the poster locally.
//!
//! Throttled to ~5 req/s (200 ms between requests) so a folder full of
//! 500 movies doesn't burst against TMDb's rate limit.
//!
//! Respects `manual_*` flags on the identity row: if the user edited a
//! field manually, enrichment leaves it alone on subsequent passes.

use crate::library::db::LibraryDb;
use crate::library::poster_cache;
use crate::tmdb;
use parking_lot::Mutex;
use rusqlite::params;
use std::path::PathBuf;
use std::sync::mpsc::{self, Sender};
use std::sync::OnceLock;
use std::thread;
use std::time::{Duration, Instant};
use tauri::{AppHandle, Emitter};

const THROTTLE_MS: u64 = 200;
/// Every N completed enrichments, print a one-line batch summary so the
/// terminal shows progress without flooding (per-identity logs would
/// produce 5–10 lines × 1200 identities = thousands of lines).
const BATCH_SUMMARY_EVERY: u32 = 25;

/// Running counters for the batch summary log. Reset between summaries.
static BATCH: OnceLock<Mutex<BatchStats>> = OnceLock::new();

#[derive(Default)]
struct BatchStats {
    started: Option<Instant>,
    success: u32,
    no_match: u32,
    skipped_already_enriched: u32,
    failed: u32,
    posters_cached: u32,
    poster_bytes: u64,
    total_processed: u32,
}

fn batch() -> &'static Mutex<BatchStats> {
    BATCH.get_or_init(|| Mutex::new(BatchStats::default()))
}

fn batch_bump_then_maybe_flush<F: FnOnce(&mut BatchStats)>(mutate: F) {
    let mut b = batch().lock();
    if b.started.is_none() {
        b.started = Some(Instant::now());
    }
    mutate(&mut b);
    b.total_processed += 1;
    if b.total_processed >= BATCH_SUMMARY_EVERY {
        let elapsed = b.started.map(|s| s.elapsed()).unwrap_or_default();
        let rate = if elapsed.as_secs_f64() > 0.0 {
            b.total_processed as f64 / elapsed.as_secs_f64()
        } else {
            0.0
        };
        let poster_mb = b.poster_bytes as f64 / (1024.0 * 1024.0);
        crate::log!(
            "library:enrich",
            "BATCH: {} processed in {:?} ({:.1}/s) — {} matched, {} no-match, {} already-enriched, {} failed, {} posters cached ({:.1} MB)",
            b.total_processed,
            elapsed,
            rate,
            b.success,
            b.no_match,
            b.skipped_already_enriched,
            b.failed,
            b.posters_cached,
            poster_mb
        );
        *b = BatchStats::default();
    }
}

enum Job {
    Enrich { identity_id: i64, force: bool },
}

struct Worker {
    job_tx: Sender<Job>,
}

static WORKER: OnceLock<Worker> = OnceLock::new();

pub fn init(app: AppHandle, db: LibraryDb, app_local_data_dir: PathBuf) {
    if WORKER.get().is_some() {
        return;
    }
    poster_cache::set_local_data_dir(&app_local_data_dir);
    let (tx, rx) = mpsc::channel::<Job>();
    let worker_app = app.clone();
    let worker_db = db.clone();
    let dir = app_local_data_dir;
    let maint_tx = tx.clone();
    thread::spawn(move || {
        let mut next_maintenance = Instant::now() + MAINTENANCE_FIRST;
        loop {
            let wait = next_maintenance.saturating_duration_since(Instant::now());
            match rx.recv_timeout(wait) {
                Ok(Job::Enrich { identity_id, force }) => {
                    // Honour a TMDb 429 Retry-After before the next call.
                    if let Some(d) = tmdb::rate_limited_for() {
                        thread::sleep(d);
                    }
                    let outcome = run_enrich(&worker_app, &worker_db, &dir, identity_id, force);
                    if outcome == Outcome::NetworkFailed {
                        // Rate-limited mid-job: wait it out and try once more.
                        if let Some(d) = tmdb::rate_limited_for() {
                            thread::sleep(d);
                            let _ = run_enrich(&worker_app, &worker_db, &dir, identity_id, force);
                        }
                    }
                    // Throttle between requests. recv_timeout above blocks
                    // until the next job (or maintenance) when idle.
                    thread::sleep(Duration::from_millis(THROTTLE_MS));
                }
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
            if Instant::now() >= next_maintenance {
                maintenance(&worker_db, &dir, &maint_tx);
                next_maintenance = Instant::now() + MAINTENANCE_EVERY;
            }
        }
    });
    let _ = WORKER.set(Worker { job_tx: tx });
}

/// First maintenance pass this long after startup, then every
/// MAINTENANCE_EVERY: retry failed enrichments whose back-off elapsed and
/// re-download posters missing from this device's cache.
const MAINTENANCE_FIRST: Duration = Duration::from_secs(120);
const MAINTENANCE_EVERY: Duration = Duration::from_secs(15 * 60);
/// Max posters re-downloaded per maintenance pass.
const POSTER_REFETCH_PER_PASS: usize = 100;
/// `library_settings` key holding `{"<identity_id>": [fail_count, last_fail_unix]}`.
const FAILURES_KEY: &str = "enrich_failures_json";

#[derive(PartialEq, Eq, Debug)]
enum Outcome {
    Done,
    NetworkFailed,
}

fn now_unix() -> i64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0)
}

/// Back-off before retrying an identity that failed `count` times.
fn retry_backoff_secs(count: i64) -> i64 {
    match count {
        i64::MIN..=1 => 3600,
        2 => 6 * 3600,
        _ => 24 * 3600,
    }
}

type FailureMap = std::collections::BTreeMap<String, (i64, i64)>;

fn read_failures(conn: &rusqlite::Connection) -> FailureMap {
    crate::library::db::get_setting(conn, FAILURES_KEY)
        .ok()
        .flatten()
        .and_then(|s| serde_json::from_str(&s).ok())
        .unwrap_or_default()
}

fn write_failures(conn: &rusqlite::Connection, m: &FailureMap) {
    let _ = crate::library::db::set_setting(
        conn,
        FAILURES_KEY,
        &serde_json::to_string(m).unwrap_or_else(|_| "{}".into()),
    );
}

fn record_failure(db: &LibraryDb, identity_id: i64) {
    let conn = db.lock();
    let mut m = read_failures(&conn);
    let e = m.entry(identity_id.to_string()).or_insert((0, 0));
    e.0 += 1;
    e.1 = now_unix();
    write_failures(&conn, &m);
}

fn clear_failure(db: &LibraryDb, identity_id: i64) {
    let conn = db.lock();
    let mut m = read_failures(&conn);
    // Only write when there was an entry: a no-op write would still bump
    // the change counter and trigger a sync push.
    if m.remove(&identity_id.to_string()).is_some() {
        write_failures(&conn, &m);
    }
}

/// Periodic pass: (1) re-queue failed enrichments whose back-off has
/// elapsed (1 h, 6 h, then daily); (2) re-download TMDb posters this
/// device's cache doesn't have (LRU-evicted, or the row was enriched on
/// another device). User-chosen thumbnails are never touched.
fn maintenance(db: &LibraryDb, dir: &std::path::Path, tx: &Sender<Job>) {
    let now = now_unix();
    let due: Vec<i64> = {
        let conn = db.lock();
        read_failures(&conn)
            .into_iter()
            .filter(|(_, (count, last))| now - last >= retry_backoff_secs(*count))
            .filter_map(|(id, _)| id.parse().ok())
            .collect()
    };
    if !due.is_empty() {
        crate::log!("library:enrich", "retrying {} failed enrichment(s)", due.len());
        for id in due {
            let _ = tx.send(Job::Enrich { identity_id: id, force: false });
        }
    }

    // Missing posters. Skip when the cache is near its cap: otherwise a
    // library bigger than the cap would evict + refetch forever.
    let cache = poster_cache::cache_dir(dir);
    let (cap, rows) = {
        let conn = db.lock();
        let cap = poster_cache::get_cap_bytes(&conn);
        let rows: Vec<(i64, String, Option<String>)> = conn
            .prepare(
                "SELECT id, poster_url, poster_local_path FROM library_identities
                  WHERE poster_url IS NOT NULL AND poster_url != ''
                    AND manual_thumbnail = 0 AND metadata_user_removed = 0
                  ORDER BY id",
            )
            .and_then(|mut st| {
                st.query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
                    .map(|it| it.flatten().collect())
            })
            .unwrap_or_default();
        (cap, rows)
    };
    let mut fetched = 0usize;
    for (id, url, stored) in rows {
        if fetched >= POSTER_REFETCH_PER_PASS {
            break;
        }
        if poster_cache::current_size_bytes(&cache) >= cap / 10 * 9 {
            break;
        }
        let local = poster_cache::cache_path_for(dir, &url);
        if local.exists() {
            if stored.is_none() {
                set_poster_path_if_null(db, id, &local);
            }
            continue;
        }
        if let Some(d) = tmdb::rate_limited_for() {
            thread::sleep(d);
        }
        match poster_cache::fetch_to_cache(db, dir, &url) {
            Ok(p) => {
                fetched += 1;
                if stored.is_none() {
                    set_poster_path_if_null(db, id, &p);
                }
            }
            Err(e) => {
                // Offline / TMDb down: stop; the next pass tries again.
                crate::log!("library:enrich", "poster refetch stopped: {e}");
                break;
            }
        }
        thread::sleep(Duration::from_millis(THROTTLE_MS));
    }
    if fetched > 0 {
        crate::log!("library:enrich", "re-downloaded {fetched} missing poster(s)");
    }
}

/// Fill poster_local_path only when it's empty. Never overwrite another
/// device's value (the DB is whole-file synced; rewriting paths would
/// ping-pong between devices). Reads resolve by basename instead
/// (`poster_cache::resolve_for_device`).
fn set_poster_path_if_null(db: &LibraryDb, identity_id: i64, p: &std::path::Path) {
    let conn = db.lock();
    let _ = conn.execute(
        "UPDATE library_identities SET poster_local_path = ?1
          WHERE id = ?2 AND poster_local_path IS NULL AND manual_thumbnail = 0",
        params![p.to_string_lossy(), identity_id],
    );
}

/// Queue an identity for enrichment. Idempotent — same id can be queued
/// repeatedly without harm (subsequent runs short-circuit on tmdb_id).
pub fn enqueue(identity_id: i64) {
    if let Some(w) = WORKER.get() {
        let _ = w.job_tx.send(Job::Enrich { identity_id, force: false });
    }
}

/// Force a re-fetch even when the row already has TMDb data. Used by the
/// "Refresh metadata" right-click action.
pub fn enqueue_force(identity_id: i64) {
    if let Some(w) = WORKER.get() {
        let _ = w.job_tx.send(Job::Enrich { identity_id, force: true });
    }
}

fn run_enrich(
    app: &AppHandle,
    db: &LibraryDb,
    app_local_data_dir: &std::path::Path,
    identity_id: i64,
    force: bool,
) -> Outcome {
    let job_started = Instant::now();
    let Some(snap) = read_snapshot(db, identity_id) else {
        crate::log!("library:enrich", "identity {identity_id} not found");
        clear_failure(db, identity_id);
        batch_bump_then_maybe_flush(|b| b.failed += 1);
        return Outcome::Done;
    };
    if snap.tmdb_id.is_some() && !force {
        clear_failure(db, identity_id);
        batch_bump_then_maybe_flush(|b| b.skipped_already_enriched += 1);
        return Outcome::Done;
    }
    // Respect the user's "Remove Metadata" action. force=true (the
    // manual Refresh / Replace path) overrides — the user is asking
    // to re-fetch right now and we'll clear the flag as part of the
    // write further down. Background enrichment from a scan does NOT
    // override; it just logs and skips.
    if snap.metadata_user_removed && !force {
        crate::log!(
            "library:enrich",
            "{identity_id} SKIP (metadata_user_removed=1 — user wiped this entry; respect that until they ask for a refresh)"
        );
        clear_failure(db, identity_id);
        batch_bump_then_maybe_flush(|b| b.skipped_already_enriched += 1);
        return Outcome::Done;
    }
    let Some(query_title) = snap.movie_title.as_deref() else {
        clear_failure(db, identity_id);
        batch_bump_then_maybe_flush(|b| b.no_match += 1);
        return Outcome::Done;
    };
    let year_u32 = snap.movie_year.and_then(|y| u32::try_from(y).ok());
    // Per-identity logs go to DEBUG band (kept terse) — the batch
    // summary is the loud one. Still surface the query for traceability.
    crate::log!(
        "library:enrich",
        "{identity_id} → search \"{query_title}\" year={year_u32:?}"
    );
    let results = match tmdb::search_with_year(query_title, year_u32) {
        Ok(r) => r,
        Err(e) => {
            crate::log!("library:enrich", "{identity_id} search FAILED: {e}");
            record_failure(db, identity_id);
            batch_bump_then_maybe_flush(|b| b.failed += 1);
            return Outcome::NetworkFailed;
        }
    };
    let best = choose_best_match(&results, snap.movie_year);
    let Some(pick) = best else {
        crate::log!(
            "library:enrich",
            "{identity_id} → no TMDb match ({} candidate(s) returned)",
            results.len()
        );
        clear_failure(db, identity_id);
        batch_bump_then_maybe_flush(|b| b.no_match += 1);
        return Outcome::Done;
    };
    let details = match tmdb::details(pick.tmdb_id) {
        Ok(d) => d,
        Err(e) => {
            crate::log!(
                "library:enrich",
                "{identity_id} details({}) FAILED: {e}",
                pick.tmdb_id
            );
            record_failure(db, identity_id);
            batch_bump_then_maybe_flush(|b| b.failed += 1);
            return Outcome::NetworkFailed;
        }
    };

    let mut poster_size: u64 = 0;
    let mut poster_succeeded = false;
    let poster_local_path: Option<String> = match details.poster_url.as_deref() {
        Some(url) => match poster_cache::fetch_to_cache(db, app_local_data_dir, url) {
            Ok(p) => {
                if let Ok(meta) = std::fs::metadata(&p) {
                    poster_size = meta.len();
                }
                poster_succeeded = true;
                Some(p.to_string_lossy().into_owned())
            }
            Err(e) => {
                crate::log!(
                    "library:enrich",
                    "{identity_id} poster cache FAILED: {e}"
                );
                None
            }
        },
        None => None,
    };

    clear_failure(db, identity_id);
    if !apply_details(db, identity_id, &snap, force, &details, poster_local_path) {
        batch_bump_then_maybe_flush(|b| b.skipped_already_enriched += 1);
        return Outcome::Done;
    }
    let _ = app.emit(
        "library:identity-updated",
        serde_json::json!({ "identity_id": identity_id }),
    );
    let _ = job_started; // duration captured in the batch summary

    batch_bump_then_maybe_flush(|b| {
        b.success += 1;
        if poster_succeeded {
            b.posters_cached += 1;
            b.poster_bytes += poster_size;
        }
    });
    Outcome::Done
}

struct IdentitySnapshot {
    tmdb_id: Option<i64>,
    movie_title: Option<String>,
    movie_year: Option<i64>,
    manual_title: bool,
    manual_year: bool,
    manual_director: bool,
    manual_plot: bool,
    manual_thumbnail: bool,
    manual_genres: bool,
    manual_stars: bool,
    /// User clicked "Remove Metadata" — auto-enrichment must skip this
    /// identity until a user-initiated "Refresh metadata" clears the
    /// flag. force=true (manual refresh) bypasses the skip and clears
    /// the flag as part of the write.
    metadata_user_removed: bool,
}

fn read_snapshot(db: &LibraryDb, identity_id: i64) -> Option<IdentitySnapshot> {
    let conn = db.lock();
    read_snapshot_conn(&conn, identity_id)
}

fn read_snapshot_conn(conn: &rusqlite::Connection, identity_id: i64) -> Option<IdentitySnapshot> {
    conn.query_row(
        "SELECT tmdb_id, movie_title, movie_year,
                manual_title, manual_year, manual_director, manual_plot, manual_thumbnail,
                manual_genres, manual_stars,
                metadata_user_removed
         FROM library_identities WHERE id = ?1",
        params![identity_id],
        |r| {
            Ok(IdentitySnapshot {
                tmdb_id: r.get(0)?,
                movie_title: r.get(1)?,
                movie_year: r.get(2)?,
                manual_title: r.get::<_, i64>(3)? != 0,
                manual_year: r.get::<_, i64>(4)? != 0,
                manual_director: r.get::<_, i64>(5)? != 0,
                manual_plot: r.get::<_, i64>(6)? != 0,
                manual_thumbnail: r.get::<_, i64>(7)? != 0,
                manual_genres: r.get::<_, i64>(8)? != 0,
                manual_stars: r.get::<_, i64>(9)? != 0,
                metadata_user_removed: r.get::<_, i64>(10)? != 0,
            })
        },
    )
    .ok()
}

fn choose_best_match(
    results: &[tmdb::TmdbSearchResult],
    expected_year: Option<i64>,
) -> Option<tmdb::TmdbSearchResult> {
    if let Some(year) = expected_year {
        if let Some(hit) = results
            .iter()
            .find(|r| r.release_year.map(|y| y as i64) == Some(year))
        {
            return Some(hit.clone());
        }
    }
    results.first().cloned()
}

/// Write TMDb details. The manual_* / metadata_user_removed flags and the
/// title/year used for the search are RE-READ inside the write
/// transaction: the network round-trip takes seconds, and a hand edit
/// made meanwhile must win (directive: "Manual-edit stickiness").
/// Returns false when nothing was written.
fn apply_details(
    db: &LibraryDb,
    identity_id: i64,
    before: &IdentitySnapshot,
    force: bool,
    d: &tmdb::TmdbMovieDetails,
    poster_local_path: Option<String>,
) -> bool {
    let now = now_unix();
    let mut conn = db.lock();
    let Ok(tx) = conn.transaction() else { return false };
    let Some(snap) = read_snapshot_conn(&tx, identity_id) else { return false };
    if !force {
        if snap.metadata_user_removed {
            crate::log!("library:enrich", "{identity_id} not written: user removed metadata during the fetch");
            return false;
        }
        // A match was set while we were fetching (the user via the TMDb
        // picker, or another pass): theirs wins.
        if snap.tmdb_id.is_some() && snap.tmdb_id != before.tmdb_id {
            crate::log!("library:enrich", "{identity_id} not written: TMDb match changed during the fetch");
            return false;
        }
        // The title/year we searched with changed (hand edit, or re-parse
        // after a rename): this result may be for the wrong movie.
        if snap.movie_title != before.movie_title || snap.movie_year != before.movie_year {
            crate::log!("library:enrich", "{identity_id} not written: title/year edited during the fetch");
            return false;
        }
    }

    // Honor manual overrides (as of NOW, inside the transaction): if the
    // user set a value by hand, leave the column untouched and only fill
    // in fields they haven't claimed.
    let title = if snap.manual_title { None } else { Some(d.title.clone()) };
    let year = if snap.manual_year { None } else { d.release_year.map(|y| y as i64) };
    let director = if snap.manual_director { None } else { d.director.clone() };
    let plot = if snap.manual_plot { None } else { Some(d.overview.clone()) };
    let poster = if snap.manual_thumbnail { None } else { poster_local_path };

    let stars_json: Option<String> = if snap.manual_stars {
        None
    } else {
        Some(serde_json::to_string(&d.top_cast).unwrap_or_else(|_| "[]".into()))
    };
    let genres_json: Option<String> = if snap.manual_genres {
        None
    } else {
        Some(serde_json::to_string(&d.genres).unwrap_or_else(|_| "[]".into()))
    };

    let res = tx.execute(
        "UPDATE library_identities SET
            tmdb_id = ?1,
            movie_title = COALESCE(?2, movie_title),
            movie_year = COALESCE(?3, movie_year),
            movie_director = COALESCE(?4, movie_director),
            movie_plot = COALESCE(?5, movie_plot),
            movie_stars_json = COALESCE(?6, movie_stars_json),
            genres_json = COALESCE(?7, genres_json),
            imdb_id = COALESCE(?8, imdb_id),
            imdb_rating = COALESCE(?9, imdb_rating),
            poster_url = COALESCE(?10, poster_url),
            poster_local_path = COALESCE(?11, poster_local_path),
            last_updated_at = ?12,
            -- We got here via the manual Refresh / Replace path (force=true)
            -- or because no metadata existed at all (re-checked above).
            -- Either way the row participates in enrichment again, so
            -- clear the wipe-was-deliberate flag.
            metadata_user_removed = 0
         WHERE id = ?13",
        params![
            d.tmdb_id as i64,
            title,
            year,
            director,
            plot,
            stars_json,
            genres_json,
            d.imdb_id,
            d.vote_average,
            d.poster_url,
            poster,
            now,
            identity_id,
        ],
    );
    res.is_ok() && tx.commit().is_ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn backoff_schedule() {
        assert_eq!(retry_backoff_secs(1), 3600);
        assert_eq!(retry_backoff_secs(2), 6 * 3600);
        assert_eq!(retry_backoff_secs(3), 24 * 3600);
        assert_eq!(retry_backoff_secs(10), 24 * 3600);
    }
}
