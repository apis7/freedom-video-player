//! Profile Hub handlers: upload, browse/search, movie + profile pages,
//! download, "My profiles", remove.

use std::collections::HashMap;
use std::net::SocketAddr;
use std::time::Instant;

use axum::extract::rejection::QueryRejection;
use axum::extract::{ConnectInfo, Path, Query, State};
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

use crate::altcha::AltchaError;
use crate::db_hub::{self, CreateError};
use crate::error::{ApiError, ApiJson};
use crate::guard::client_ip_from;
use crate::profiles::{self, MovieForm};
use crate::ratelimit::retry_secs;
use crate::routes::{with_cookie, Session};
use crate::state::{unix_now, AppState};

const RECENT_DEFAULT: i64 = 20;
const RECENT_MAX: i64 = 50;
const SEARCH_LIMIT: i64 = 30;
const SEARCH_MAX_CHARS: usize = 200;

type Params = Result<Query<HashMap<String, String>>, QueryRejection>;

fn params(q: Params) -> Result<HashMap<String, String>, ApiError> {
    q.map(|Query(m)| m).map_err(|_| ApiError::bad_request("bad_request", "Invalid query string."))
}

fn profile_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "profile_not_found", "That profile isn’t on the Hub (it may have been removed).")
}

fn movie_not_found() -> ApiError {
    ApiError::new(StatusCode::NOT_FOUND, "movie_not_found", "That movie isn’t on the Hub.")
}

fn path_id(raw: &str, not_found: fn() -> ApiError) -> Result<i64, ApiError> {
    profiles::parse_id(raw).ok_or_else(not_found)
}

/// Remove a stored file unless a live profile still uses it.
async fn drop_file_if_unused(st: &AppState, sha: &str) {
    match db_hub::sha_in_use(&st.db, sha).await {
        Ok(false) => {
            if let Err(e) = st.store.remove(sha).await {
                tracing::warn!(error = %e, "could not delete a stored profile file");
            }
        }
        Ok(true) => {}
        Err(e) => tracing::warn!(error = %e, "could not check whether a profile file is still used"),
    }
}

/// After an account is deleted (its rows cascade away): delete files nobody uses now.
pub async fn drop_files_if_unused(st: &AppState, shas: &[String]) {
    for sha in shas {
        drop_file_if_unused(st, sha).await;
    }
}

// ---------- public reads ----------

pub async fn recent(State(st): State<AppState>, q: Params) -> Result<Response, ApiError> {
    let p = params(q)?;
    let limit = p.get("limit").and_then(|v| v.parse::<i64>().ok()).unwrap_or(RECENT_DEFAULT).clamp(1, RECENT_MAX);
    let rows = db_hub::recent(&st.db, limit).await?;
    Ok(Json(json!({ "profiles": rows.iter().map(|r| r.card()).collect::<Vec<_>>() })).into_response())
}

pub async fn search_movies(State(st): State<AppState>, q: Params) -> Result<Response, ApiError> {
    let p = params(q)?;
    let raw = p.get("q").map(|s| s.trim()).unwrap_or("");
    if raw.is_empty() {
        return Err(ApiError::bad_request("query_required", "Type a movie title, or an IMDb id or link."));
    }
    if raw.chars().count() > SEARCH_MAX_CHARS {
        return Err(ApiError::bad_request("query_too_long", "That search is too long."));
    }
    let year = match p.get("year").map(|s| s.trim()).filter(|s| !s.is_empty()) {
        None => None,
        Some(y) => Some(
            y.parse::<i32>()
                .ok()
                .filter(|y| (profiles::MIN_YEAR..=profiles::MAX_YEAR).contains(y))
                .ok_or_else(|| ApiError::bad_request("invalid_year", "The year should be four digits, like 1999."))?,
        ),
    };
    if let Some(imdb) = profiles::parse_imdb_id(raw) {
        let movies = db_hub::movies_by_imdb(&st.db, &imdb).await?;
        return Ok(Json(json!({ "imdb_id": imdb, "movies": movies })).into_response());
    }
    let norm = profiles::normalize_title(raw);
    if norm.is_empty() {
        return Err(ApiError::bad_request("query_required", "Type a movie title, or an IMDb id or link."));
    }
    let like = format!("%{}%", profiles::like_escape(&norm));
    let movies = db_hub::search_movies(&st.db, &norm, &like, year, SEARCH_LIMIT).await?;
    Ok(Json(json!({ "imdb_id": null, "movies": movies })).into_response())
}

pub async fn movie(State(st): State<AppState>, Path(raw): Path<String>) -> Result<Response, ApiError> {
    let id = path_id(&raw, movie_not_found)?;
    let m = db_hub::movie(&st.db, id).await?.ok_or_else(movie_not_found)?;
    let rows = db_hub::movie_profiles(&st.db, id).await?;
    Ok(Json(json!({ "movie": m, "profiles": rows.iter().map(|r| r.card()).collect::<Vec<_>>() })).into_response())
}

pub async fn profile(State(st): State<AppState>, Path(raw): Path<String>) -> Result<Response, ApiError> {
    let id = path_id(&raw, profile_not_found)?;
    let row = db_hub::active_profile(&st.db, id).await?.ok_or_else(profile_not_found)?;
    let versions = db_hub::versions(&st.db, row.lineage_id).await?;
    Ok(Json(row.detail(&versions)).into_response())
}

// ---------- signed in ----------

pub async fn download(
    State(st): State<AppState>,
    session: Session,
    Path(raw): Path<String>,
) -> Result<Response, ApiError> {
    let id = path_id(&raw, profile_not_found)?;
    let (sha, uploader_id, movie_title, name) = db_hub::download_target(&st.db, id).await?.ok_or_else(profile_not_found)?;
    let bytes = st.store.get(&sha).await.map_err(|e| {
        tracing::error!(profile_id = id, error = %e, "stored profile file missing or unreadable");
        ApiError::new(StatusCode::INTERNAL_SERVER_ERROR, "file_unavailable", "That profile’s file can’t be read right now. Please try again later.")
    })?;
    if uploader_id != session.user.id {
        db_hub::record_download(&st.db, id, session.user.id).await?;
    }
    let filename = profiles::download_filename(&movie_title, &name);
    let mut res = (StatusCode::OK, bytes).into_response();
    let h = res.headers_mut();
    h.insert(header::CONTENT_TYPE, HeaderValue::from_static("application/octet-stream"));
    if let Ok(v) = HeaderValue::from_str(&profiles::content_disposition(&filename)) {
        h.insert(header::CONTENT_DISPOSITION, v);
    }
    Ok(with_cookie(res, session.renewed_cookie))
}

#[derive(Deserialize)]
pub struct UploadReq {
    #[serde(default)]
    free: String,
    #[serde(default)]
    imdb_id: Option<String>,
    #[serde(default)]
    title: Option<String>,
    #[serde(default)]
    year: Option<i32>,
    #[serde(default)]
    altcha: String,
}

pub async fn upload(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    session: Session,
    ApiJson(req): ApiJson<UploadReq>,
) -> Result<Response, ApiError> {
    let ip = client_ip_from(&ConnectInfo(peer), &headers).to_string();
    let user_key = session.user.id.to_string();
    let now = Instant::now();
    if let Err(wait) = st.upload_limits.check(&user_key, &ip, now) {
        let mut e = ApiError::rate_limited(retry_secs(wait));
        e.message = format!(
            "You’ve reached the upload limit ({} an hour, {} a day). Please try again later.",
            profiles::UPLOADS_PER_HOUR,
            profiles::UPLOADS_PER_DAY
        );
        return Err(e);
    }
    if db_hub::uploads_last_day(&st.db).await? >= profiles::UPLOADS_SITE_PER_DAY {
        let mut e = ApiError::rate_limited(60 * 60);
        e.message = "The Hub has taken as many uploads as it can for today. Please try again tomorrow.".into();
        return Err(e);
    }

    // Validate first (cheap to fix), then spend the captcha.
    let prepared = tokio::task::spawn_blocking(move || {
        let form = MovieForm { imdb_id: req.imdb_id.as_deref(), title: req.title.as_deref(), year: req.year };
        profiles::prepare(&req.free, &form).map(|p| (p, req.altcha))
    })
    .await
    .map_err(|_| ApiError::internal())?;
    let (prepared, altcha) = prepared?;

    let unix = unix_now();
    if let Err(e) = st.altcha.verify(&altcha, unix).and_then(|v| st.used_challenges.spend(&v, unix)) {
        let message = match e {
            AltchaError::Expired => "The anti-robot check expired. Please run it again.",
            AltchaError::AlreadyUsed => "That anti-robot check was already used. Please run it again.",
            _ => "The anti-robot check didn’t pass. Please run it again.",
        };
        return Err(ApiError::bad_request("captcha_invalid", message));
    }

    let duplicate = |id: Option<i64>| {
        let e = ApiError::new(StatusCode::CONFLICT, "duplicate", "This profile is already on the Hub.");
        match id {
            Some(id) => e.with("profile_id", json!(id)),
            None => e,
        }
    };
    if let Some(existing) = db_hub::active_by_sha(&st.db, &prepared.sha256).await? {
        return Err(duplicate(Some(existing)));
    }

    let mut tx = st.db.begin().await?;
    let created = match db_hub::create_profile(&mut *tx, session.user.id, &prepared).await {
        Ok(c) => c,
        Err(CreateError::Duplicate) => {
            drop(tx);
            return Err(duplicate(db_hub::active_by_sha(&st.db, &prepared.sha256).await?));
        }
        Err(CreateError::VersionRace) => {
            return Err(ApiError::new(StatusCode::CONFLICT, "busy", "Another upload of this profile is in progress. Please try again."))
        }
        Err(CreateError::Db(e)) => return Err(e.into()),
    };
    if let Err(e) = st.store.put(&prepared.sha256, &prepared.bytes).await {
        tracing::error!(error = %e, "could not write an uploaded profile file");
        return Err(ApiError::internal()); // tx rolls back on drop
    }
    if let Err(e) = tx.commit().await {
        drop_file_if_unused(&st, &prepared.sha256).await;
        return Err(e.into());
    }
    st.upload_limits.record(&user_key, &ip, now);
    tracing::info!(
        user_id = session.user.id,
        profile_id = created.id,
        movie_id = created.movie_id,
        version = created.version,
        signed = prepared.signed,
        "profile uploaded"
    );
    let res = (StatusCode::CREATED, Json(json!({ "id": created.id, "movie_id": created.movie_id, "version": created.version })))
        .into_response();
    Ok(with_cookie(res, session.renewed_cookie))
}

pub async fn my_profiles(State(st): State<AppState>, session: Session) -> Result<Response, ApiError> {
    let rows = db_hub::user_profiles(&st.db, session.user.id).await?;
    let res = Json(json!({ "profiles": rows.iter().map(|r| r.card()).collect::<Vec<_>>() })).into_response();
    Ok(with_cookie(res, session.renewed_cookie))
}

pub async fn delete_profile(
    State(st): State<AppState>,
    session: Session,
    Path(raw): Path<String>,
    ApiJson(_body): ApiJson<Value>,
) -> Result<Response, ApiError> {
    let id = path_id(&raw, profile_not_found)?;
    let sha = db_hub::remove_profile(&st.db, id, session.user.id).await?.ok_or_else(|| {
        ApiError::new(StatusCode::NOT_FOUND, "profile_not_found", "That profile isn’t one of your live uploads.")
    })?;
    drop_file_if_unused(&st, &sha).await;
    tracing::info!(user_id = session.user.id, profile_id = id, "profile removed by its uploader");
    Ok(with_cookie(Json(json!({ "ok": true })).into_response(), session.renewed_cookie))
}
