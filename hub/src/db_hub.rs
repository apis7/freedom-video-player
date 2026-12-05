//! SQL for the profile Hub (movies, profiles, downloads). Plain `sqlx::query`,
//! like `db.rs`: builds without a database; the schema is in migrations/0002.

use serde::Serialize;
use serde_json::{json, Value};
use sqlx::{FromRow, PgConnection, PgPool};
use time::format_description::well_known::Rfc3339;
use time::OffsetDateTime;

use crate::profiles::Prepared;

fn rfc3339(t: &OffsetDateTime) -> String {
    t.format(&Rfc3339).unwrap_or_default()
}

// ---------- rows ----------

#[derive(Debug, FromRow)]
pub struct ProfileRow {
    pub id: i64,
    pub lineage_id: i64,
    pub version: i32,
    pub name: String,
    pub uploader: String,
    pub snip_count: i32,
    pub total_cut_ms: i64,
    pub total_affected_ms: i64,
    pub categories: Value,
    pub maps_filtered_tier: Option<String>,
    pub maps_filtered_summary: Option<String>,
    pub maps_unfiltered_tier: Option<String>,
    pub maps_unfiltered_summary: Option<String>,
    pub has_agenda_notice: bool,
    pub agenda_notice: Option<String>,
    pub agenda_author: Option<String>,
    pub duration_ms: i64,
    pub signed: bool,
    pub signer_pubkey: Option<String>,
    pub created_at: OffsetDateTime,
    pub movie_id: i64,
    pub movie_title: String,
    pub movie_year: Option<i32>,
    pub movie_imdb_id: Option<String>,
    pub downloads: i64,
    pub finished_at: Option<OffsetDateTime>,
    pub source: Option<Value>,
    pub uploader_id: i64,
}

/// `{src}` is `profiles` or the `latest_profiles` view. `downloads` counts the
/// distinct accounts that downloaded any version of the profile.
fn select_from(src: &str) -> String {
    format!(
        "SELECT p.id, p.lineage_id, p.version, p.name, COALESCE(p.author, u.username) AS uploader,
                p.snip_count, p.total_cut_ms, p.total_affected_ms, p.categories,
                p.maps_filtered_tier, p.maps_filtered_summary, p.maps_unfiltered_tier, p.maps_unfiltered_summary,
                p.has_agenda_notice, p.agenda_notice, p.agenda_author, p.duration_ms,
                p.signed, p.signer_pubkey, p.created_at,
                m.id AS movie_id, m.title AS movie_title, m.year AS movie_year, m.imdb_id AS movie_imdb_id,
                (SELECT count(DISTINCT d.user_id) FROM downloads d JOIN profiles q ON q.id = d.profile_id
                  WHERE q.lineage_id = p.lineage_id) AS downloads,
                p.completed_at AS finished_at, p.source, p.uploader_id
         FROM {src} p
         JOIN movies m ON m.id = p.movie_id
         JOIN users u ON u.id = p.uploader_id"
    )
}

fn maps_json(tier: &Option<String>, summary: &Option<String>) -> Value {
    match tier {
        Some(t) => json!({ "tier": t, "summary": summary.clone().unwrap_or_default() }),
        None => Value::Null,
    }
}

impl ProfileRow {
    fn movie_json(&self) -> Value {
        json!({ "id": self.movie_id, "title": self.movie_title, "year": self.movie_year, "imdb_id": self.movie_imdb_id })
    }

    /// For lists and cards.
    pub fn card(&self) -> Value {
        json!({
            "id": self.id,
            "name": self.name,
            "version": self.version,
            "uploader": self.uploader,
            "snip_count": self.snip_count,
            "total_cut_ms": self.total_cut_ms,
            "total_affected_ms": self.total_affected_ms,
            "duration_ms": self.duration_ms,
            "categories": self.categories,
            "maps_filtered": self.maps_filtered_tier,
            "maps_unfiltered": self.maps_unfiltered_tier,
            "has_agenda_notice": self.has_agenda_notice,
            "signed": self.signed,
            "downloads": self.downloads,
            "created_at": rfc3339(&self.created_at),
            "finished_at": self.finished_at.as_ref().map(rfc3339),
            "source": self.source,
            "movie": self.movie_json(),
        })
    }

    /// The profile page. Never the snip times, never the file.
    pub fn detail(&self, versions: &[VersionRow]) -> Value {
        let mut v = self.card();
        let o = v.as_object_mut().expect("object");
        o.insert("maps_filtered".into(), maps_json(&self.maps_filtered_tier, &self.maps_filtered_summary));
        o.insert("maps_unfiltered".into(), maps_json(&self.maps_unfiltered_tier, &self.maps_unfiltered_summary));
        o.insert(
            "agenda_notice".into(),
            match &self.agenda_notice {
                Some(t) if self.has_agenda_notice => json!({ "text": t, "author": self.agenda_author }),
                _ => Value::Null,
            },
        );
        o.insert("signer_pubkey".into(), json!(self.signer_pubkey));
        o.insert(
            "versions".into(),
            Value::Array(
                versions
                    .iter()
                    .map(|r| json!({ "id": r.id, "version": r.version, "created_at": rfc3339(&r.created_at) }))
                    .collect(),
            ),
        );
        o.insert("latest_id".into(), json!(versions.first().map(|r| r.id).unwrap_or(self.id)));
        v
    }
}

#[derive(Debug, FromRow)]
pub struct VersionRow {
    pub id: i64,
    pub version: i32,
    pub created_at: OffsetDateTime,
}

#[derive(Debug, FromRow, Serialize)]
pub struct MovieRow {
    pub id: i64,
    pub imdb_id: Option<String>,
    pub title: String,
    pub year: Option<i32>,
    pub profile_count: i64,
}

// ---------- reads ----------

pub async fn recent(pool: &PgPool, limit: i64) -> Result<Vec<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(&format!("{} ORDER BY p.created_at DESC, p.id DESC LIMIT $1", select_from("latest_profiles")))
        .bind(limit)
        .fetch_all(pool)
        .await
}

pub async fn active_profile(pool: &PgPool, id: i64) -> Result<Option<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(&format!("{} WHERE p.id = $1 AND p.status = 'active'", select_from("profiles")))
        .bind(id)
        .fetch_optional(pool)
        .await
}

/// Active versions of a lineage, newest first.
pub async fn versions(pool: &PgPool, lineage_id: i64) -> Result<Vec<VersionRow>, sqlx::Error> {
    sqlx::query_as::<_, VersionRow>(
        "SELECT id, version, created_at FROM profiles WHERE lineage_id = $1 AND status = 'active' ORDER BY version DESC",
    )
    .bind(lineage_id)
    .fetch_all(pool)
    .await
}

const MOVIE_COLS: &str = "m.id, m.imdb_id, m.title, m.year, count(lp.id) AS profile_count";

pub async fn movie(pool: &PgPool, id: i64) -> Result<Option<MovieRow>, sqlx::Error> {
    sqlx::query_as::<_, MovieRow>(&format!(
        "SELECT {MOVIE_COLS} FROM movies m LEFT JOIN latest_profiles lp ON lp.movie_id = m.id
         WHERE m.id = $1 GROUP BY m.id"
    ))
    .bind(id)
    .fetch_optional(pool)
    .await
}

pub async fn movie_profiles(pool: &PgPool, movie_id: i64) -> Result<Vec<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(&format!(
        "{} WHERE p.movie_id = $1 ORDER BY downloads DESC, p.created_at DESC LIMIT 200",
        select_from("latest_profiles")
    ))
    .bind(movie_id)
    .fetch_all(pool)
    .await
}

/// Movies that have at least one live profile, by IMDb id.
pub async fn movies_by_imdb(pool: &PgPool, imdb_id: &str) -> Result<Vec<MovieRow>, sqlx::Error> {
    sqlx::query_as::<_, MovieRow>(&format!(
        "SELECT {MOVIE_COLS} FROM movies m JOIN latest_profiles lp ON lp.movie_id = m.id
         WHERE m.imdb_id = $1 GROUP BY m.id"
    ))
    .bind(imdb_id)
    .fetch_all(pool)
    .await
}

/// Films from one year that have at least one live profile, by title.
pub async fn movies_by_year(pool: &PgPool, year: i32, limit: i64) -> Result<Vec<MovieRow>, sqlx::Error> {
    sqlx::query_as::<_, MovieRow>(&format!(
        "SELECT {MOVIE_COLS} FROM movies m JOIN latest_profiles lp ON lp.movie_id = m.id
         WHERE m.year = $1
         GROUP BY m.id
         ORDER BY m.title
         LIMIT $2"
    ))
    .bind(year)
    .bind(limit)
    .fetch_all(pool)
    .await
}

/// Tolerant title search: substring match OR trigram similarity, on the
/// normalised title. Exact matches first, then most similar.
pub async fn search_movies(
    pool: &PgPool,
    title_norm: &str,
    like_pattern: &str,
    year: Option<i32>,
    limit: i64,
) -> Result<Vec<MovieRow>, sqlx::Error> {
    sqlx::query_as::<_, MovieRow>(&format!(
        "SELECT {MOVIE_COLS} FROM movies m JOIN latest_profiles lp ON lp.movie_id = m.id
         WHERE (m.title_norm LIKE $1 ESCAPE '\\' OR m.title_norm % $2)
           AND ($3::int IS NULL OR m.year = $3)
         GROUP BY m.id
         ORDER BY (m.title_norm = $2) DESC, similarity(m.title_norm, $2) DESC, m.title, m.year
         LIMIT $4"
    ))
    .bind(like_pattern)
    .bind(title_norm)
    .bind(year)
    .bind(limit)
    .fetch_all(pool)
    .await
}

pub async fn user_profiles(pool: &PgPool, user_id: i64) -> Result<Vec<ProfileRow>, sqlx::Error> {
    sqlx::query_as::<_, ProfileRow>(&format!(
        "{} WHERE p.uploader_id = $1 AND p.status = 'active' ORDER BY p.created_at DESC, p.id DESC",
        select_from("profiles")
    ))
    .bind(user_id)
    .fetch_all(pool)
    .await
}

// ---------- uploads ----------

/// Uploads in the last 24 hours, site-wide (removed ones included: they were uploads).
pub async fn uploads_last_day(pool: &PgPool) -> Result<i64, sqlx::Error> {
    sqlx::query_scalar("SELECT count(*) FROM profiles WHERE created_at > now() - interval '24 hours'")
        .fetch_one(pool)
        .await
}

pub async fn active_by_sha(pool: &PgPool, sha: &str) -> Result<Option<i64>, sqlx::Error> {
    sqlx::query_scalar("SELECT id FROM profiles WHERE file_sha256 = $1 AND status = 'active'")
        .bind(sha)
        .fetch_optional(pool)
        .await
}

pub async fn sha_in_use(pool: &PgPool, sha: &str) -> Result<bool, sqlx::Error> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM profiles WHERE file_sha256 = $1 AND status = 'active')")
        .bind(sha)
        .fetch_one(pool)
        .await
}

/// Find the movie for an upload, creating it if needed:
/// by IMDb id; else an IMDb-less movie with the same normalised title (+ year)
/// gets the id; else by title + year; else a new movie.
async fn find_or_create_movie(c: &mut PgConnection, p: &Prepared) -> Result<i64, sqlx::Error> {
    let m = &p.movie;
    if let Some(imdb) = &m.imdb_id {
        if let Some(id) = sqlx::query_scalar::<_, i64>("SELECT id FROM movies WHERE imdb_id = $1")
            .bind(imdb)
            .fetch_optional(&mut *c)
            .await?
        {
            return Ok(id);
        }
        let adopt: Option<i64> = sqlx::query_scalar(
            "SELECT id FROM movies WHERE imdb_id IS NULL AND title_norm = $1 AND year IS NOT DISTINCT FROM $2
             ORDER BY id LIMIT 1 FOR UPDATE",
        )
        .bind(&m.title_norm)
        .bind(m.year)
        .fetch_optional(&mut *c)
        .await?;
        if let Some(id) = adopt {
            sqlx::query("UPDATE movies SET imdb_id = $2 WHERE id = $1").bind(id).bind(imdb).execute(&mut *c).await?;
            return Ok(id);
        }
        return sqlx::query_scalar(
            "INSERT INTO movies (imdb_id, title, title_norm, year) VALUES ($1, $2, $3, $4)
             ON CONFLICT (imdb_id) DO UPDATE SET imdb_id = EXCLUDED.imdb_id RETURNING id",
        )
        .bind(imdb)
        .bind(&m.title)
        .bind(&m.title_norm)
        .bind(m.year)
        .fetch_one(&mut *c)
        .await;
    }
    // No IMDb id: same title, same year (or any year when none was given,
    // preferring a movie without one).
    if let Some(id) = sqlx::query_scalar::<_, i64>(
        "SELECT id FROM movies WHERE title_norm = $1 AND ($2::int IS NULL OR year = $2)
         ORDER BY (year IS NULL) DESC, id LIMIT 1",
    )
    .bind(&m.title_norm)
    .bind(m.year)
    .fetch_optional(&mut *c)
    .await?
    {
        return Ok(id);
    }
    sqlx::query_scalar("INSERT INTO movies (title, title_norm, year) VALUES ($1, $2, $3) RETURNING id")
        .bind(&m.title)
        .bind(&m.title_norm)
        .bind(m.year)
        .fetch_one(&mut *c)
        .await
}

pub struct Created {
    pub id: i64,
    pub movie_id: i64,
    pub version: i32,
}

pub enum CreateError {
    /// Same stored file already live (unique index), with its id when known.
    Duplicate,
    /// Two uploads raced for the same next version number.
    VersionRace,
    Db(sqlx::Error),
}

impl From<sqlx::Error> for CreateError {
    fn from(e: sqlx::Error) -> Self {
        if let Some(db) = e.as_database_error() {
            if db.is_unique_violation() {
                match db.constraint() {
                    Some("profiles_active_sha_key") => return CreateError::Duplicate,
                    Some("profiles_lineage_version_key") => return CreateError::VersionRace,
                    _ => {}
                }
            }
        }
        CreateError::Db(e)
    }
}

/// Insert the profile row (and movie if new) inside the caller's transaction.
/// Same uploader + same movie + same profile name (case-insensitive) = a new
/// version of their existing profile.
pub async fn create_profile(
    c: &mut PgConnection,
    uploader_id: i64,
    p: &Prepared,
    author_display: &str,
) -> Result<Created, CreateError> {
    let movie_id = find_or_create_movie(c, p).await?;
    let name_lower = p.name.to_lowercase();
    let prev: Option<(i64, i64, i32)> = sqlx::query_as(
        "SELECT id, lineage_id, version FROM profiles
         WHERE uploader_id = $1 AND movie_id = $2 AND name_lower = $3 AND status = 'active'
         ORDER BY version DESC LIMIT 1",
    )
    .bind(uploader_id)
    .bind(movie_id)
    .bind(&name_lower)
    .fetch_optional(&mut *c)
    .await?;
    let id: i64 = sqlx::query_scalar("SELECT nextval(pg_get_serial_sequence('profiles', 'id'))")
        .fetch_one(&mut *c)
        .await?;
    let (lineage_id, version, previous) = match prev {
        Some((pid, lineage, v)) => (lineage, v + 1, Some(pid)),
        None => (id, 1, None),
    };
    let s = &p.summary;
    let (mf_t, mf_s) = p.maps_filtered.as_ref().map(|m| (Some(&m.tier), Some(&m.summary))).unwrap_or((None, None));
    let (mu_t, mu_s) = p.maps_unfiltered.as_ref().map(|m| (Some(&m.tier), Some(&m.summary))).unwrap_or((None, None));
    let (an_text, an_author) = match &p.agenda_notice {
        Some((t, a)) => (Some(t.as_str()), a.as_deref()),
        None => (None, None),
    };
    sqlx::query(
        "INSERT INTO profiles (
            id, lineage_id, version, previous_version_id, movie_id, uploader_id, name, name_lower,
            file_sha256, file_size, snip_count, total_cut_ms, total_affected_ms, categories,
            maps_filtered_tier, maps_filtered_summary, maps_unfiltered_tier, maps_unfiltered_summary,
            has_agenda_notice, agenda_notice, agenda_author,
            duration_ms, container, codec, phash_samples, signed, signer_pubkey,
            author, completed_at, source)
         VALUES ($1,$2,$3,$4,$5,$6,$7,$8,$9,$10,$11,$12,$13,$14,$15,$16,$17,$18,$19,$20,$21,$22,$23,$24,$25,$26,$27,
                 $28, to_timestamp($29::bigint), $30)",
    )
    .bind(id)
    .bind(lineage_id)
    .bind(version)
    .bind(previous)
    .bind(movie_id)
    .bind(uploader_id)
    .bind(&p.name)
    .bind(&name_lower)
    .bind(&p.sha256)
    .bind(p.bytes.len() as i32)
    .bind(s.snip_count as i32)
    .bind(s.total_cut_ms as i64)
    .bind(s.total_affected_ms as i64)
    .bind(serde_json::to_value(&s.categories).unwrap_or(Value::Array(vec![])))
    .bind(mf_t)
    .bind(mf_s)
    .bind(mu_t)
    .bind(mu_s)
    .bind(an_text.is_some())
    .bind(an_text)
    .bind(an_author)
    .bind(p.duration_ms.min(i64::MAX as u64) as i64)
    .bind(&p.container)
    .bind(&p.codec)
    .bind(&p.phash_samples)
    .bind(p.signed)
    .bind(&p.signer_pubkey)
    .bind(author_display)
    .bind(p.completed_at)
    .bind(&p.source)
    .execute(&mut *c)
    .await?;
    Ok(Created { id, movie_id, version })
}

// ---------- downloads and removal ----------

/// The stored file's hash and uploader of a live profile.
pub async fn download_target(pool: &PgPool, id: i64) -> Result<Option<(String, i64, String, String)>, sqlx::Error> {
    sqlx::query_as(
        "SELECT p.file_sha256, p.uploader_id, m.title, p.name FROM profiles p JOIN movies m ON m.id = p.movie_id
         WHERE p.id = $1 AND p.status = 'active'",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// Count a unique download (once per account per profile).
pub async fn record_download(pool: &PgPool, profile_id: i64, user_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("INSERT INTO downloads (profile_id, user_id) VALUES ($1, $2) ON CONFLICT DO NOTHING")
        .bind(profile_id)
        .bind(user_id)
        .execute(pool)
        .await
        .map(|_| ())
}

/// Mark the owner's live profile removed. Returns its file hash, or None when
/// it isn't theirs / doesn't exist / is already removed.
pub async fn remove_profile(pool: &PgPool, id: i64, owner_id: i64) -> Result<Option<String>, sqlx::Error> {
    sqlx::query_scalar(
        "UPDATE profiles SET status = 'removed', removed_at = now()
         WHERE id = $1 AND uploader_id = $2 AND status = 'active' RETURNING file_sha256",
    )
    .bind(id)
    .bind(owner_id)
    .fetch_optional(pool)
    .await
}

/// File hashes of every profile row of a user (before the account is deleted).
pub async fn user_file_shas(pool: &PgPool, user_id: i64) -> Result<Vec<String>, sqlx::Error> {
    sqlx::query_scalar("SELECT DISTINCT file_sha256 FROM profiles WHERE uploader_id = $1")
        .bind(user_id)
        .fetch_all(pool)
        .await
}

// ---------- matching ("profiles for my file") ----------

#[derive(Debug, FromRow)]
struct CandidateRow {
    id: i64,
    duration_ms: i64,
    container: String,
    codec: String,
    phash_samples: Value,
}

/// Latest live versions whose stored duration is within `[lo, hi]` ms,
/// closest length first.
pub async fn match_candidates(
    pool: &PgPool,
    lo: i64,
    hi: i64,
    target: i64,
    limit: i64,
) -> Result<Vec<crate::matching::Stored>, sqlx::Error> {
    let rows = sqlx::query_as::<_, CandidateRow>(
        "SELECT id, duration_ms, container, codec, phash_samples FROM latest_profiles
         WHERE duration_ms BETWEEN $1 AND $2
         ORDER BY abs(duration_ms - $3), id DESC
         LIMIT $4",
    )
    .bind(lo)
    .bind(hi)
    .bind(target)
    .bind(limit)
    .fetch_all(pool)
    .await?;
    Ok(rows
        .into_iter()
        .map(|r| crate::matching::Stored {
            id: r.id,
            duration_ms: r.duration_ms,
            container: r.container,
            codec: r.codec,
            phash_samples: r.phash_samples,
        })
        .collect())
}

/// Cards for these (latest, live) profile ids, in no particular order.
pub async fn profiles_by_ids(pool: &PgPool, ids: &[i64]) -> Result<Vec<ProfileRow>, sqlx::Error> {
    if ids.is_empty() {
        return Ok(Vec::new());
    }
    sqlx::query_as::<_, ProfileRow>(&format!("{} WHERE p.id = ANY($1)", select_from("latest_profiles")))
        .bind(ids)
        .fetch_all(pool)
        .await
}

// ---------- pseudonyms ----------

/// Who may publish under this pseudonym: `Ok(true)` if `user_id` owns it or
/// it's free (and isn't another account's username), `Ok(false)` otherwise.
pub async fn pseudonym_available(pool: &PgPool, name_lower: &str, user_id: i64) -> Result<bool, sqlx::Error> {
    let owner: Option<i64> = sqlx::query_scalar("SELECT user_id FROM pseudonyms WHERE name_lower = $1")
        .bind(name_lower)
        .fetch_optional(pool)
        .await?;
    if let Some(o) = owner {
        return Ok(o == user_id);
    }
    // Nobody may publish under another account's username.
    let clash: bool = sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM users WHERE username_lower = $1 AND id <> $2)")
        .bind(name_lower)
        .bind(user_id)
        .fetch_one(pool)
        .await?;
    Ok(!clash)
}

/// Claim the pseudonym for `user_id` inside the upload's transaction.
/// `Ok(false)` when another account got it first.
pub async fn claim_pseudonym(c: &mut PgConnection, display: &str, name_lower: &str, user_id: i64) -> Result<bool, sqlx::Error> {
    sqlx::query("INSERT INTO pseudonyms (name_lower, display, user_id) VALUES ($1, $2, $3) ON CONFLICT (name_lower) DO NOTHING")
        .bind(name_lower)
        .bind(display)
        .bind(user_id)
        .execute(&mut *c)
        .await?;
    let owner: i64 = sqlx::query_scalar("SELECT user_id FROM pseudonyms WHERE name_lower = $1")
        .bind(name_lower)
        .fetch_one(&mut *c)
        .await?;
    Ok(owner == user_id)
}
