//! HTTP handlers under /api.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use axum::extract::{ConnectInfo, FromRequestParts, State};
use axum::http::request::Parts;
use axum::http::{header, HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::{Deserialize, Serialize};
use serde_json::json;
use time::format_description::well_known::Rfc3339;

use crate::altcha::AltchaError;
use crate::cookie;
use crate::db::{self, Conflict, UserRow};
use crate::error::{ApiError, ApiJson};
use crate::guard::client_ip_from;
use crate::ratelimit::retry_secs;
use crate::state::{unix_now, AppState};
use crate::validate;

const USER_AGENT_MAX: usize = 200;

// ---------- responses ----------

#[derive(Serialize)]
pub struct Me {
    username: String,
    email: Option<String>,
    has_email: bool,
    created_at: String,
}

impl From<&UserRow> for Me {
    fn from(u: &UserRow) -> Self {
        Me {
            username: u.username.clone(),
            email: u.email.clone(),
            has_email: u.email.is_some(),
            created_at: u.created_at.format(&Rfc3339).unwrap_or_default(),
        }
    }
}

pub fn with_cookie(mut res: Response, set_cookie: Option<String>) -> Response {
    if let Some(c) = set_cookie.and_then(|c| HeaderValue::from_str(&c).ok()) {
        res.headers_mut().append(header::SET_COOKIE, c);
    }
    res
}

fn ok() -> Response {
    Json(json!({ "ok": true })).into_response()
}

// ---------- session extractor ----------

/// The signed-in user. Rejects with 401 when there's no live session.
/// Renews the session (and re-sends the cookie) at most once a day.
pub struct Session {
    pub user: UserRow,
    pub id_hash: [u8; 32],
    /// `Set-Cookie` to send back when the session was just renewed.
    pub renewed_cookie: Option<String>,
}

impl FromRequestParts<AppState> for Session {
    type Rejection = ApiError;

    async fn from_request_parts(parts: &mut Parts, st: &AppState) -> Result<Self, Self::Rejection> {
        // Browser-only endpoints never take an app token (and a request that
        // carries one skipped the Origin check, so its cookie isn't trusted).
        if crate::app_auth::has_bearer_scheme(&parts.headers) {
            return Err(ApiError::new(
                StatusCode::FORBIDDEN,
                "browser_only",
                "This can only be done on the FVP website.",
            ));
        }
        let token = cookie::read(&parts.headers).ok_or_else(ApiError::unauthorized)?;
        let id_hash = cookie::hash_token(&token);
        let (user, needs_renewal) = db::session_user(&st.db, &id_hash).await?.ok_or_else(ApiError::unauthorized)?;
        let renewed_cookie = if needs_renewal {
            db::renew_session(&st.db, &id_hash, cookie::SESSION_DAYS).await?;
            Some(cookie::build(&token, st.cfg.cookie_secure))
        } else {
            None
        };
        Ok(Session { user, id_hash, renewed_cookie })
    }
}

async fn start_session(st: &AppState, user_id: i64, headers: &HeaderMap) -> Result<String, ApiError> {
    let token = cookie::new_token();
    let ua = headers
        .get(header::USER_AGENT)
        .and_then(|v| v.to_str().ok())
        .map(|s| s.chars().take(USER_AGENT_MAX).collect::<String>());
    db::create_session(&st.db, &cookie::hash_token(&token), user_id, cookie::SESSION_DAYS, ua.as_deref()).await?;
    Ok(cookie::build(&token, st.cfg.cookie_secure))
}

/// Login-style password check shared by login (website and app) and the
/// "current password" confirmations: rate-limited per IP and per
/// (IP, username), so nobody can lock an account's owner out; constant-ish time.
async fn check_password_limited(
    st: &AppState,
    ip_key: &str,
    user_key: &str,
    password: &str,
    phc: Option<&str>,
) -> Result<bool, ApiError> {
    let now = Instant::now();
    // Reserve the attempt first (counts as a failure until proven right), so
    // parallel guesses can't all pass the check during the slow hash.
    if let Err(wait) = st.login.begin(ip_key, user_key, now) {
        return Err(ApiError::rate_limited(retry_secs(wait)));
    }
    let ok = st.verify_password(password.to_string(), phc.map(str::to_string)).await?;
    if ok {
        st.login.succeeded_after_begin(ip_key, user_key, now);
    }
    Ok(ok)
}

/// Spends a captcha solution: the per-IP spend limit first (failed sign-ups
/// and uploads count too, so one address can't fill the spent-challenge
/// store), then verify and mark it used.
pub fn spend_captcha(st: &AppState, ip: &str, payload: &str) -> Result<(), ApiError> {
    let now = Instant::now();
    if let Err(wait) = st.captcha_spend_ip.check(ip, now) {
        return Err(ApiError::rate_limited(retry_secs(wait)));
    }
    let unix = unix_now();
    let v = st.altcha.verify(payload, unix).map_err(captcha_error)?;
    st.used_challenges.spend(&v, unix).map_err(captcha_error)?;
    st.captcha_spend_ip.record(ip, now);
    Ok(())
}

pub fn captcha_error(e: AltchaError) -> ApiError {
    let message = match e {
        AltchaError::Expired => "The anti-robot check expired. Please run it again.",
        AltchaError::AlreadyUsed => "That anti-robot check was already used. Please run it again.",
        _ => "The anti-robot check didn’t pass. Please run it again.",
    };
    ApiError::bad_request("captcha_invalid", message)
}

// ---------- handlers ----------

pub async fn health(State(st): State<AppState>) -> Response {
    match tokio::time::timeout(Duration::from_secs(3), db::ping(&st.db)).await {
        Ok(Ok(())) => Json(json!({ "ok": true })).into_response(),
        _ => (StatusCode::SERVICE_UNAVAILABLE, Json(json!({ "ok": false, "error": "database_unavailable" })))
            .into_response(),
    }
}

pub async fn captcha_challenge(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
) -> Result<Response, ApiError> {
    let ip = client_ip_from(&ConnectInfo(peer), &headers).to_string();
    let now = Instant::now();
    if let Err(wait) = st.challenge_ip.check(&ip, now) {
        return Err(ApiError::rate_limited(retry_secs(wait)));
    }
    st.challenge_ip.record(&ip, now);
    let c = st.altcha.create(unix_now(), &mut rand::rngs::OsRng);
    Ok(Json(c).into_response())
}

#[derive(Deserialize)]
pub struct SignupReq {
    username: String,
    password: String,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    ack_no_reset: bool,
    #[serde(default)]
    altcha: String,
    #[serde(default)]
    website_url_confirm: String,
    #[serde(default)]
    form_ms: Option<u64>,
}

pub async fn signup(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<SignupReq>,
) -> Result<Response, ApiError> {
    let ip = client_ip_from(&ConnectInfo(peer), &headers).to_string();
    let now = Instant::now();
    if let Err(wait) = st.signup_ip.check(&ip, now) {
        let mut e = ApiError::rate_limited(retry_secs(wait));
        e.message = "Too many new accounts from your network recently. Please try again later.".into();
        return Err(e);
    }

    let username = req.username.trim().to_string();
    let username_lower = validate::username(&username)?;
    validate::password(&req.password, &username)?;
    let email = validate::email(req.email.as_deref())?;
    if email.is_none() && !req.ack_no_reset {
        return Err(ApiError::bad_request(
            "ack_required",
            "Without an email, please tick the box to confirm you understand a lost password can't be reset.",
        ));
    }

    if crate::formcheck::refuse("signup", &req.website_url_confirm, req.form_ms) {
        return Err(captcha_error(AltchaError::WrongSolution));
    }
    spend_captcha(&st, &ip, &req.altcha)?;

    let hash = st.hash_password(req.password).await?;
    let user = match db::create_user(&st.db, &username, &username_lower, &hash, email.as_deref()).await? {
        Ok(u) => u,
        Err(Conflict::Username) => {
            return Err(ApiError::new(StatusCode::CONFLICT, "username_taken", "That username is taken. Please pick another."))
        }
        Err(Conflict::Email) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "email_taken",
                "That email address is already used by another account.",
            ))
        }
    };
    st.signup_ip.record(&ip, now);
    tracing::info!(user_id = user.id, has_email = user.email.is_some(), "account created");

    let set_cookie = start_session(&st, user.id, &headers).await?;
    Ok(with_cookie((StatusCode::CREATED, Json(Me::from(&user))).into_response(), Some(set_cookie)))
}

#[derive(Deserialize)]
pub struct LoginReq {
    username: String,
    password: String,
}

/// Username + password check for the website's and the app's sign-in:
/// rate-limited per IP and per username, one generic error, timing that
/// doesn't reveal whether the account exists.
pub async fn authenticate(st: &AppState, ip: &str, username: &str, password: &str) -> Result<UserRow, ApiError> {
    // Bound the key size; anything longer than a valid username can't match one anyway.
    let user_key: String = username.trim().to_ascii_lowercase().chars().take(validate::USERNAME_MAX + 1).collect();

    let user = if user_key.is_empty() || user_key.chars().count() > validate::USERNAME_MAX {
        None
    } else {
        db::user_by_username(&st.db, &user_key).await?
    };
    let pw_ok = check_password_limited(st, ip, &user_key, password, user.as_ref().map(|u| u.password_hash.as_str())).await?;
    let user = match (pw_ok, user) {
        (true, Some(u)) => u,
        _ => return Err(ApiError::wrong_credentials()),
    };
    if user.status != "active" {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "account_suspended",
            "This account is suspended. Contact us if you think this is a mistake.",
        ));
    }
    Ok(user)
}

pub async fn login(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    ApiJson(req): ApiJson<LoginReq>,
) -> Result<Response, ApiError> {
    let ip = client_ip_from(&ConnectInfo(peer), &headers).to_string();
    let user = authenticate(&st, &ip, &req.username, &req.password).await?;
    tracing::info!(user_id = user.id, "signed in");
    let set_cookie = start_session(&st, user.id, &headers).await?;
    Ok(with_cookie(Json(Me::from(&user)).into_response(), Some(set_cookie)))
}

pub async fn logout(State(st): State<AppState>, headers: HeaderMap) -> Result<Response, ApiError> {
    if let Some(token) = cookie::read(&headers) {
        db::delete_session(&st.db, &cookie::hash_token(&token)).await?;
    }
    Ok(with_cookie(ok(), Some(cookie::clear(st.cfg.cookie_secure))))
}

/// Website session or app token.
pub async fn me(auth: crate::app_auth::Auth) -> Response {
    with_cookie(Json(Me::from(&auth.user)).into_response(), auth.renewed_cookie)
}

/// `GET /api/account/session` → `{ "me": {...} }` or `{ "me": null }`, always
/// 200. The website's header asks this on every page; a signed-out visitor
/// is normal, not an error, so it shouldn't produce a 401 in the console.
pub async fn session(auth: Option<crate::app_auth::Auth>) -> Response {
    match auth {
        Some(a) => with_cookie(Json(serde_json::json!({ "me": Me::from(&a.user) })).into_response(), a.renewed_cookie),
        None => Json(serde_json::json!({ "me": null })).into_response(),
    }
}

async fn confirm_current_password(
    st: &AppState,
    peer: SocketAddr,
    headers: &HeaderMap,
    user: &UserRow,
    current_password: &str,
) -> Result<(), ApiError> {
    let ip = client_ip_from(&ConnectInfo(peer), headers).to_string();
    let user_key = user.username.to_ascii_lowercase();
    if check_password_limited(st, &ip, &user_key, current_password, Some(&user.password_hash)).await? {
        Ok(())
    } else {
        Err(ApiError::wrong_password())
    }
}

#[derive(Deserialize)]
pub struct PasswordReq {
    current_password: String,
    new_password: String,
}

pub async fn change_password(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    session: Session,
    ApiJson(req): ApiJson<PasswordReq>,
) -> Result<Response, ApiError> {
    validate::password(&req.new_password, &session.user.username)?;
    confirm_current_password(&st, peer, &headers, &session.user, &req.current_password).await?;
    let hash = st.hash_password(req.new_password).await?;
    db::set_password(&st.db, session.user.id, &hash).await?;
    let ended = db::delete_other_sessions(&st.db, session.user.id, &session.id_hash).await?;
    // The desktop app is another device: its sign-ins end too.
    let apps_ended = db::delete_user_app_tokens(&st.db, session.user.id).await?;
    tracing::info!(user_id = session.user.id, other_sessions_ended = ended, apps_ended, "password changed");
    Ok(with_cookie(ok(), session.renewed_cookie))
}

#[derive(Deserialize)]
pub struct EmailReq {
    #[serde(default)]
    email: Option<String>,
    current_password: String,
    #[serde(default)]
    ack_no_reset: bool,
}

pub async fn change_email(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    session: Session,
    ApiJson(req): ApiJson<EmailReq>,
) -> Result<Response, ApiError> {
    let email = validate::email(req.email.as_deref())?;
    if email.is_none() && !req.ack_no_reset {
        return Err(ApiError::bad_request(
            "ack_required",
            "To remove your email, please tick the box to confirm you understand a lost password can't be reset.",
        ));
    }
    confirm_current_password(&st, peer, &headers, &session.user, &req.current_password).await?;
    if email.is_some() {
        if let Err(wait) = st.email_change_user.try_acquire(&session.user.id.to_string(), Instant::now()) {
            return Err(ApiError::rate_limited(retry_secs(wait)));
        }
    }
    match db::set_email(&st.db, session.user.id, email.as_deref()).await? {
        Ok(()) => {}
        Err(_) => {
            return Err(ApiError::new(
                StatusCode::CONFLICT,
                "email_taken",
                "That email address is already used by another account.",
            ))
        }
    }
    tracing::info!(user_id = session.user.id, has_email = email.is_some(), "email changed");
    let mut user = session.user.clone();
    user.email = email;
    Ok(with_cookie(Json(Me::from(&user)).into_response(), session.renewed_cookie))
}

#[derive(Deserialize)]
pub struct DeleteReq {
    current_password: String,
    #[serde(default)]
    confirm: String,
}

pub async fn delete_account(
    State(st): State<AppState>,
    ConnectInfo(peer): ConnectInfo<SocketAddr>,
    headers: HeaderMap,
    session: Session,
    ApiJson(req): ApiJson<DeleteReq>,
) -> Result<Response, ApiError> {
    if req.confirm != "DELETE" {
        return Err(ApiError::bad_request("confirm_required", "Type DELETE (in capitals) to confirm."));
    }
    confirm_current_password(&st, peer, &headers, &session.user, &req.current_password).await?;
    // Their profiles (and download records) go with the account (ON DELETE CASCADE);
    // note the stored files first so the ones nobody else uses can be deleted after.
    let shas = crate::db_hub::user_file_shas(&st.db, session.user.id).await?;
    db::delete_user(&st.db, session.user.id).await?;
    crate::hub_routes::drop_files_if_unused(&st, &shas).await;
    tracing::info!(user_id = session.user.id, profiles = shas.len(), "account deleted");
    Ok(with_cookie(ok(), Some(cookie::clear(st.cfg.cookie_secure))))
}

pub async fn not_found() -> ApiError {
    ApiError::not_found()
}

pub async fn method_not_allowed() -> ApiError {
    ApiError::new(StatusCode::METHOD_NOT_ALLOWED, "method_not_allowed", "That method isn't allowed here.")
}
