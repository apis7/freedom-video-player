//! All SQL lives here. Plain `sqlx::query` (no compile-time checked macros), so
//! the crate builds without a database; the schema is in `migrations/`.

use sqlx::{FromRow, PgPool};
use time::OffsetDateTime;

#[derive(Debug, Clone, FromRow)]
pub struct UserRow {
    pub id: i64,
    pub username: String,
    pub password_hash: String,
    pub email: Option<String>,
    pub status: String,
    pub created_at: OffsetDateTime,
    /// The site owner's account(s): exempt from the per-account and per-IP
    /// upload limits. Set by hand in the database; no UI.
    pub is_admin: bool,
}

const USER_COLS: &str = "u.id, u.username, u.password_hash, u.email, u.status, u.created_at, u.is_admin";

/// A unique-constraint clash the API reports to the user.
#[derive(Debug, PartialEq, Eq)]
pub enum Conflict {
    Username,
    Email,
}

fn conflict_of(e: &sqlx::Error) -> Option<Conflict> {
    let db = e.as_database_error()?;
    if !db.is_unique_violation() {
        return None;
    }
    match db.constraint() {
        Some("users_username_lower_key") => Some(Conflict::Username),
        Some("users_email_lower_key") => Some(Conflict::Email),
        _ => None,
    }
}

pub async fn ping(pool: &PgPool) -> Result<(), sqlx::Error> {
    sqlx::query("SELECT 1").execute(pool).await.map(|_| ())
}

pub async fn user_by_username(pool: &PgPool, username_lower: &str) -> Result<Option<UserRow>, sqlx::Error> {
    sqlx::query_as::<_, UserRow>(&format!("SELECT {USER_COLS} FROM users u WHERE u.username_lower = $1"))
        .bind(username_lower)
        .fetch_optional(pool)
        .await
}

pub async fn create_user(
    pool: &PgPool,
    username: &str,
    username_lower: &str,
    password_hash: &str,
    email: Option<&str>,
) -> Result<Result<UserRow, Conflict>, sqlx::Error> {
    let r = sqlx::query_as::<_, UserRow>(&format!(
        "INSERT INTO users AS u (username, username_lower, password_hash, email)
         VALUES ($1, $2, $3, $4) RETURNING {USER_COLS}"
    ))
    .bind(username)
    .bind(username_lower)
    .bind(password_hash)
    .bind(email)
    .fetch_one(pool)
    .await;
    match r {
        Ok(u) => Ok(Ok(u)),
        Err(e) => match conflict_of(&e) {
            Some(c) => Ok(Err(c)),
            None => Err(e),
        },
    }
}

pub async fn create_session(
    pool: &PgPool,
    id_hash: &[u8],
    user_id: i64,
    days: i64,
    user_agent: Option<&str>,
) -> Result<(), sqlx::Error> {
    sqlx::query(
        "INSERT INTO sessions (id_hash, user_id, expires_at, user_agent)
         VALUES ($1, $2, now() + make_interval(days => $3::int), $4)",
    )
    .bind(id_hash)
    .bind(user_id)
    .bind(days as i32)
    .bind(user_agent)
    .execute(pool)
    .await
    .map(|_| ())
}

#[derive(Debug, FromRow)]
struct SessionUserRow {
    id: i64,
    username: String,
    password_hash: String,
    email: Option<String>,
    status: String,
    created_at: OffsetDateTime,
    is_admin: bool,
    needs_renewal: bool,
}

/// The active user behind a live session, and whether the session is due its
/// (at most daily) sliding renewal.
pub async fn session_user(pool: &PgPool, id_hash: &[u8]) -> Result<Option<(UserRow, bool)>, sqlx::Error> {
    let row = sqlx::query_as::<_, SessionUserRow>(&format!(
        "SELECT {USER_COLS}, (s.last_seen_at < now() - interval '1 day') AS needs_renewal
         FROM sessions s JOIN users u ON u.id = s.user_id
         WHERE s.id_hash = $1 AND s.expires_at > now() AND u.status = 'active'"
    ))
    .bind(id_hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        (
            UserRow {
                id: r.id,
                username: r.username,
                password_hash: r.password_hash,
                email: r.email,
                status: r.status,
                created_at: r.created_at,
                is_admin: r.is_admin,
            },
            r.needs_renewal,
        )
    }))
}

pub async fn renew_session(pool: &PgPool, id_hash: &[u8], days: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE sessions SET last_seen_at = now(), expires_at = now() + make_interval(days => $2::int)
         WHERE id_hash = $1",
    )
    .bind(id_hash)
    .bind(days as i32)
    .execute(pool)
    .await
    .map(|_| ())
}

pub async fn delete_session(pool: &PgPool, id_hash: &[u8]) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM sessions WHERE id_hash = $1").bind(id_hash).execute(pool).await.map(|_| ())
}

pub async fn delete_other_sessions(pool: &PgPool, user_id: i64, keep: &[u8]) -> Result<u64, sqlx::Error> {
    sqlx::query("DELETE FROM sessions WHERE user_id = $1 AND id_hash <> $2")
        .bind(user_id)
        .bind(keep)
        .execute(pool)
        .await
        .map(|r| r.rows_affected())
}

pub async fn delete_expired_sessions(pool: &PgPool) -> Result<u64, sqlx::Error> {
    sqlx::query("DELETE FROM sessions WHERE expires_at <= now()").execute(pool).await.map(|r| r.rows_affected())
}

pub async fn set_password(pool: &PgPool, user_id: i64, password_hash: &str) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE users SET password_hash = $2, updated_at = now() WHERE id = $1")
        .bind(user_id)
        .bind(password_hash)
        .execute(pool)
        .await
        .map(|_| ())
}

pub async fn set_email(pool: &PgPool, user_id: i64, email: Option<&str>) -> Result<Result<(), Conflict>, sqlx::Error> {
    let r = sqlx::query(
        "UPDATE users SET email = $2, email_verified = FALSE, updated_at = now() WHERE id = $1",
    )
    .bind(user_id)
    .bind(email)
    .execute(pool)
    .await;
    match r {
        Ok(_) => Ok(Ok(())),
        Err(e) => match conflict_of(&e) {
            Some(c) => Ok(Err(c)),
            None => Err(e),
        },
    }
}

/// Deletes the user; their sessions go with them (ON DELETE CASCADE).
pub async fn delete_user(pool: &PgPool, user_id: i64) -> Result<(), sqlx::Error> {
    sqlx::query("DELETE FROM users WHERE id = $1").bind(user_id).execute(pool).await.map(|_| ())
}

// ---------- app tokens (desktop app sign-ins) ----------

/// Keep at most this many app sign-ins per account; signing in on one more
/// device ends the least recently used.
pub const MAX_APP_TOKENS_PER_USER: i64 = 20;

pub async fn create_app_token(
    pool: &PgPool,
    token_hash: &[u8],
    user_id: i64,
    device_name: &str,
    days: i64,
) -> Result<(), sqlx::Error> {
    let mut tx = pool.begin().await?;
    sqlx::query(
        "INSERT INTO app_tokens (token_hash, user_id, device_name, expires_at)
         VALUES ($1, $2, $3, now() + make_interval(days => $4::int))",
    )
    .bind(token_hash)
    .bind(user_id)
    .bind(device_name)
    .bind(days as i32)
    .execute(&mut *tx)
    .await?;
    sqlx::query(
        "DELETE FROM app_tokens WHERE user_id = $1 AND id NOT IN (
            SELECT id FROM app_tokens WHERE user_id = $1 ORDER BY last_used_at DESC, id DESC LIMIT $2)",
    )
    .bind(user_id)
    .bind(MAX_APP_TOKENS_PER_USER)
    .execute(&mut *tx)
    .await?;
    tx.commit().await
}

#[derive(Debug, FromRow)]
struct AppTokenUserRow {
    id: i64,
    username: String,
    password_hash: String,
    email: Option<String>,
    status: String,
    created_at: OffsetDateTime,
    is_admin: bool,
    token_id: i64,
    needs_renewal: bool,
}

/// The active user behind a live app token, the token's id, and whether the
/// token is due its (at most daily) sliding renewal.
pub async fn app_token_user(pool: &PgPool, token_hash: &[u8]) -> Result<Option<(UserRow, i64, bool)>, sqlx::Error> {
    let row = sqlx::query_as::<_, AppTokenUserRow>(&format!(
        "SELECT {USER_COLS}, t.id AS token_id, (t.last_used_at < now() - interval '1 day') AS needs_renewal
         FROM app_tokens t JOIN users u ON u.id = t.user_id
         WHERE t.token_hash = $1 AND t.expires_at > now() AND u.status = 'active'"
    ))
    .bind(token_hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        (
            UserRow {
                id: r.id,
                username: r.username,
                password_hash: r.password_hash,
                email: r.email,
                status: r.status,
                created_at: r.created_at,
                is_admin: r.is_admin,
            },
            r.token_id,
            r.needs_renewal,
        )
    }))
}

pub async fn renew_app_token(pool: &PgPool, token_id: i64, days: i64) -> Result<(), sqlx::Error> {
    sqlx::query(
        "UPDATE app_tokens SET last_used_at = now(), expires_at = now() + make_interval(days => $2::int)
         WHERE id = $1",
    )
    .bind(token_id)
    .bind(days as i32)
    .execute(pool)
    .await
    .map(|_| ())
}

pub async fn delete_app_token_by_hash(pool: &PgPool, token_hash: &[u8]) -> Result<u64, sqlx::Error> {
    sqlx::query("DELETE FROM app_tokens WHERE token_hash = $1")
        .bind(token_hash)
        .execute(pool)
        .await
        .map(|r| r.rows_affected())
}

/// Owner only. `false` when it isn't theirs or doesn't exist.
pub async fn delete_app_token(pool: &PgPool, token_id: i64, user_id: i64) -> Result<bool, sqlx::Error> {
    sqlx::query("DELETE FROM app_tokens WHERE id = $1 AND user_id = $2")
        .bind(token_id)
        .bind(user_id)
        .execute(pool)
        .await
        .map(|r| r.rows_affected() > 0)
}

pub async fn delete_user_app_tokens(pool: &PgPool, user_id: i64) -> Result<u64, sqlx::Error> {
    sqlx::query("DELETE FROM app_tokens WHERE user_id = $1")
        .bind(user_id)
        .execute(pool)
        .await
        .map(|r| r.rows_affected())
}

#[derive(Debug, FromRow)]
pub struct AppTokenRow {
    pub id: i64,
    pub device_name: String,
    pub created_at: OffsetDateTime,
    pub last_used_at: OffsetDateTime,
}

/// The account's live app sign-ins, most recently used first.
pub async fn user_app_tokens(pool: &PgPool, user_id: i64) -> Result<Vec<AppTokenRow>, sqlx::Error> {
    sqlx::query_as::<_, AppTokenRow>(
        "SELECT id, device_name, created_at, last_used_at FROM app_tokens
         WHERE user_id = $1 AND expires_at > now() ORDER BY last_used_at DESC, id DESC",
    )
    .bind(user_id)
    .fetch_all(pool)
    .await
}

pub async fn delete_expired_app_tokens(pool: &PgPool) -> Result<u64, sqlx::Error> {
    sqlx::query("DELETE FROM app_tokens WHERE expires_at <= now()").execute(pool).await.map(|r| r.rows_affected())
}
