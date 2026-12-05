//! Sign-ins from the FVP desktop app: long-lived bearer tokens.
//!
//! The app can't use the browser's `fvp_session` cookie, so `POST /api/app/login`
//! returns a token (32 random bytes, base64url, like session tokens). Only its
//! SHA-256 is stored (`app_tokens.token_hash`). The app sends it as
//! `Authorization: Bearer <token>` to the app-facing endpoints (download,
//! upload, `me`, "my profiles", app logout). Expiry is 180 days, sliding:
//! renewed at most once a day when used. Tokens never appear in logs.
//!
//! Account management (password, email, delete, revoking app sign-ins) stays
//! browser-only: it takes the cookie session, never a bearer token.

use std::net::SocketAddr;

use axum::extract::{ConnectInfo, FromRequestParts, Path, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;
use time::format_description::well_known::Rfc3339;

use crate::cookie;
use crate::db::{self, UserRow};
use crate::error::{ApiError, ApiJson};
use crate::guard::client_ip_from;
use crate::profiles;
use crate::routes::{authenticate, with_cookie, Session};
use crate::state::AppState;

pub const APP_TOKEN_DAYS: i64 = 180;
pub const DEVICE_NAME_MAX: usize = 100;
const DEFAULT_DEVICE_NAME: &str = "FVP desktop app";

/// What the `Authorization` header says.
#[derive(Debug, PartialEq, Eq)]
pub enum Bearer {
    /// No `Authorization: Bearer …` header.
    Absent,
    /// A well-formed token.
    Token(String),
    /// `Bearer` with something that can't be one of our tokens.
    Malformed,
}

fn bearer_value(headers: &HeaderMap) -> Option<&str> {
    let v = headers.get(header::AUTHORIZATION)?.to_str().ok()?.trim();
    let (scheme, rest) = v.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(rest.trim())
}

/// True when the request uses bearer auth at all (used by the CSRF guard).
pub fn has_bearer_scheme(headers: &HeaderMap) -> bool {
    bearer_value(headers).is_some()
}

pub fn bearer(headers: &HeaderMap) -> Bearer {
    match bearer_value(headers) {
        None => Bearer::Absent,
        Some(t) if cookie::token_looks_valid(t) => Bearer::Token(t.to_string()),
        Some(_) => Bearer::Malformed,
    }
}

/// Device name as shown on the account page: cleaned, at most 100 characters,
/// a neutral default when empty.
pub fn clean_device_name(raw: &str) -> String {
    let s: String = profiles::clean_text(raw).chars().take(DEVICE_NAME_MAX).collect();
    let s = s.trim().to_string();
    if s.is_empty() {
        DEFAULT_DEVICE_NAME.to_string()
    } else {
        s
    }
}

fn session_ended() -> ApiError {
    ApiError::new(
        StatusCode::UNAUTHORIZED,
        "unauthorized",
        "You are not signed in, or your sign-in has ended. Please sign in again.",
    )
}

/// The signed-in user, from an app token (`Authorization: Bearer`) or, when
/// there is none, the browser session cookie. Used by the endpoints both the
/// website and the desktop app call.
pub struct Auth {
    pub user: UserRow,
    /// `Set-Cookie` to send back when a cookie session was just renewed.
    pub renewed_cookie: Option<String>,
    /// Set when the request used an app token.
    pub app_token_id: Option<i64>,
}

impl FromRequestParts<AppState> for Auth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        match bearer(&parts.headers) {
            Bearer::Token(t) => {
                let hash = cookie::hash_token(&t);
                let (user, token_id, needs_renewal) =
                    db::app_token_user(&st.db, &hash).await?.ok_or_else(session_ended)?;
                if needs_renewal {
                    db::renew_app_token(&st.db, token_id, APP_TOKEN_DAYS).await?;
                }
                Ok(Auth { user, renewed_cookie: None, app_token_id: Some(token_id) })
            }
            Bearer::Malformed => Err(session_ended()),
            Bearer::Absent => {
                let s = Session::from_request_parts(parts, st).await?;
                Ok(Auth { user: s.user, renewed_cookie: s.renewed_cookie, app_token_id: None })
            }
        }
    }
}

/// `Option<Auth>`: signed in → Some, signed out (or session ended) → None.
/// Database errors still fail the request.
impl axum::extract::OptionalFromRequestParts<AppState> for Auth {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Option<Self>, Self::Rejection> {
        match <Auth as FromRequestParts<AppState>>::from_request_parts(parts, st).await {
            Ok(a) => Ok(Some(a)),
            Err(e) if e.is_unauthorized() => Ok(None),
            Err(e) => Err(e),
        }
    }
}

// ---------- handlers ----------

#[derive(Deserialize)]
pub struct AppLoginReq {
    username: String,
    password: String,
    #[serde(default)]
    device_name: String,
}

/// `POST /api/app/login` → `{ token, username }`. Same checks and rate
/// limits as the website's sign-in; no cookie is set.
pub async fn login(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<AppLoginReq>,
) -> Result<Response, ApiError> {
    let ip = client_ip_from(&ConnectInfo(peer), &headers).to_string();
    let user = authenticate(&st, &ip, &req.username, &req.password).await?;
    let token = cookie::new_token();
    let device = clean_device_name(&req.device_name);
    db::create_app_token(&st.db, &cookie::hash_token(&token), user.id, &device, APP_TOKEN_DAYS).await?;
    tracing::info!(user_id = user.id, "signed in from the app");
    Ok(Json(json!({ "token": token, "username": user.username })).into_response())
}

/// `POST /api/app/logout` (bearer): revokes the token. Idempotent.
pub async fn logout(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    match bearer(&headers) {
        Bearer::Token(t) => {
            let n = db::delete_app_token_by_hash(&st.db, &cookie::hash_token(&t)).await?;
            if n > 0 {
                tracing::info!("app sign-in ended by the app");
            }
            Ok(Json(json!({ "ok": true })).into_response())
        }
        _ => Err(ApiError::unauthorized()),
    }
}

/// `GET /api/account/apps` (website session): the account's app sign-ins.
pub async fn list(State(st): State<AppState>, session: Session) -> Result<Response, ApiError> {
    let rows = db::user_app_tokens(&st.db, session.user.id).await?;
    let apps: Vec<_> = rows
        .iter()
        .map(|r| {
            json!({
                "id": r.id,
                "device_name": r.device_name,
                "created_at": r.created_at.format(&Rfc3339).unwrap_or_default(),
                "last_used_at": r.last_used_at.format(&Rfc3339).unwrap_or_default(),
            })
        })
        .collect();
    Ok(with_cookie(Json(json!({ "apps": apps })).into_response(), session.renewed_cookie))
}

/// `POST /api/account/apps/:id/revoke` (website session): sign that device out.
pub async fn revoke(
    State(st): State<AppState>,
    session: Session,
    Path(raw): Path<String>,
    ApiJson(_body): ApiJson<serde_json::Value>,
) -> Result<Response, ApiError> {
    let not_found = || ApiError::new(StatusCode::NOT_FOUND, "app_not_found", "That app sign-in has already ended.");
    let id = profiles::parse_id(&raw).ok_or_else(not_found)?;
    if !db::delete_app_token(&st.db, id, session.user.id).await? {
        return Err(not_found());
    }
    tracing::info!(user_id = session.user.id, "app sign-in ended from the website");
    Ok(with_cookie(Json(json!({ "ok": true })).into_response(), session.renewed_cookie))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn auth(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, HeaderValue::from_str(v).unwrap());
        h
    }

    #[test]
    fn bearer_extraction() {
        let t = cookie::new_token();
        assert_eq!(bearer(&auth(&format!("Bearer {t}"))), Bearer::Token(t.clone()));
        assert_eq!(bearer(&auth(&format!("bearer   {t} "))), Bearer::Token(t.clone()));
        assert_eq!(bearer(&auth(&format!("BEARER {t}"))), Bearer::Token(t.clone()));
        assert_eq!(bearer(&auth("Bearer short")), Bearer::Malformed);
        assert_eq!(bearer(&auth("Bearer ")), Bearer::Absent); // trimmed: no space-separated value
        assert_eq!(bearer(&auth(&format!("Bearer {t}x"))), Bearer::Malformed);
        assert_eq!(bearer(&auth(&format!("Basic {t}"))), Bearer::Absent);
        assert_eq!(bearer(&HeaderMap::new()), Bearer::Absent);
        assert!(has_bearer_scheme(&auth("Bearer short")));
        assert!(!has_bearer_scheme(&auth("Basic abc")));
        assert!(!has_bearer_scheme(&HeaderMap::new()));
    }

    #[test]
    fn tokens_hash_like_sessions() {
        let t = cookie::new_token();
        assert!(cookie::token_looks_valid(&t));
        assert_eq!(cookie::hash_token(&t), cookie::hash_token(&t));
        assert_ne!(cookie::hash_token(&t), cookie::hash_token(&cookie::new_token()));
        // The raw token is never what's stored.
        assert_ne!(cookie::hash_token(&t).to_vec(), t.as_bytes().to_vec());
    }

    #[test]
    fn device_names() {
        assert_eq!(clean_device_name("  My   PC \u{0007}"), "My PC");
        assert_eq!(clean_device_name(""), DEFAULT_DEVICE_NAME);
        assert_eq!(clean_device_name(" \n "), DEFAULT_DEVICE_NAME);
        assert_eq!(clean_device_name(&"x".repeat(300)).chars().count(), DEVICE_NAME_MAX);
    }
}
