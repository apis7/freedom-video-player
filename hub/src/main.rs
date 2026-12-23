//! FVP Hub API — accounts (phase 2), the profile Hub (phase 3) and the
//! desktop app's access to it (phase 4: app sign-in, matching).

mod altcha;
mod app_auth;
mod config;
mod cookie;
mod db;
mod db_hub;
mod error;
mod formcheck;
mod guard;
mod hub_routes;
mod matching;
mod password;
mod profiles;
mod ratelimit;
mod routes;
mod state;
mod storage;
mod validate;
mod wordlist;

use std::io::{Read, Write};
use std::net::{SocketAddr, TcpStream};
use std::time::{Duration, Instant};

use axum::extract::DefaultBodyLimit;
use axum::http::{header, HeaderValue};
use axum::routing::{get, post};
use axum::{middleware, Router};
use sqlx::postgres::PgPoolOptions;
use tower_http::set_header::SetResponseHeaderLayer;
use tower_http::trace::{DefaultMakeSpan, DefaultOnResponse, TraceLayer};
use tracing::Level;

use crate::config::Config;
use crate::state::{unix_now, AppState};

pub const BODY_LIMIT_BYTES: usize = 16 * 1024;

pub fn app(state: AppState) -> Router {
    Router::new()
        .route("/api/health", get(routes::health))
        .route("/api/captcha/challenge", get(routes::captcha_challenge))
        .route("/api/account/signup", post(routes::signup))
        .route("/api/account/login", post(routes::login))
        .route("/api/account/logout", post(routes::logout))
        .route("/api/account/me", get(routes::me))
        .route("/api/account/password", post(routes::change_password))
        .route("/api/account/email", post(routes::change_email))
        .route("/api/account/delete", post(routes::delete_account))
        .route("/api/account/profiles", get(hub_routes::my_profiles))
        .route("/api/account/apps", get(app_auth::list))
        .route("/api/account/apps/{id}/revoke", post(app_auth::revoke))
        .route("/api/app/login", post(app_auth::login))
        .route("/api/app/logout", post(app_auth::logout))
        .route("/api/match", post(hub_routes::match_profiles))
        .route("/api/hub/recent", get(hub_routes::recent))
        .route("/api/movies/search", get(hub_routes::search_movies))
        .route("/api/account/session", get(routes::session))
        .route("/api/movies/{id}", get(hub_routes::movie))
        // Uploads carry the whole .free file: their own, larger body limit.
        .route(
            "/api/profiles",
            post(hub_routes::upload).layer(DefaultBodyLimit::max(profiles::UPLOAD_BODY_LIMIT)),
        )
        .route("/api/profiles/{id}", get(hub_routes::profile))
        .route("/api/profiles/{id}/download", get(hub_routes::download))
        .route("/api/profiles/{id}/delete", post(hub_routes::delete_profile))
        .fallback(routes::not_found)
        .method_not_allowed_fallback(routes::method_not_allowed)
        .layer(middleware::from_fn_with_state(state.clone(), guard::csrf))
        .layer(DefaultBodyLimit::max(BODY_LIMIT_BYTES))
        .layer(SetResponseHeaderLayer::overriding(header::CACHE_CONTROL, HeaderValue::from_static("no-store")))
        .layer(SetResponseHeaderLayer::overriding(
            header::X_CONTENT_TYPE_OPTIONS,
            HeaderValue::from_static("nosniff"),
        ))
        // Logs method, path, status and latency only: no headers, bodies or cookies.
        .layer(
            TraceLayer::new_for_http()
                .make_span_with(DefaultMakeSpan::new().level(Level::INFO))
                .on_response(DefaultOnResponse::new().level(Level::INFO)),
        )
        .with_state(state)
}

/// `fvp-hub healthcheck`: for the Docker HEALTHCHECK (the slim image has no curl).
fn healthcheck() -> ! {
    let port = std::env::var("BIND_ADDR")
        .ok()
        .and_then(|a| a.parse::<SocketAddr>().ok())
        .map(|a| a.port())
        .unwrap_or(8080);
    let result = (|| -> std::io::Result<bool> {
        let mut s = TcpStream::connect_timeout(&SocketAddr::from(([127, 0, 0, 1], port)), Duration::from_secs(3))?;
        s.set_read_timeout(Some(Duration::from_secs(5)))?;
        s.write_all(b"GET /api/health HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")?;
        let mut buf = [0u8; 16];
        let n = s.read(&mut buf)?;
        Ok(buf[..n].starts_with(b"HTTP/1.1 200"))
    })();
    std::process::exit(if matches!(result, Ok(true)) { 0 } else { 1 });
}

#[tokio::main]
async fn main() {
    if std::env::args().nth(1).as_deref() == Some("healthcheck") {
        healthcheck();
    }

    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| "info,sqlx=warn".into()),
        )
        .with_target(false)
        .init();

    let cfg = match Config::from_env() {
        Ok(c) => c,
        Err(e) => {
            eprintln!("fvp-hub: can't start, configuration is incomplete:\n{e}");
            std::process::exit(2);
        }
    };

    // The database container may still be starting: retry for about a minute.
    let mut attempt = 0;
    let pool = loop {
        attempt += 1;
        match PgPoolOptions::new()
            .max_connections(10)
            .acquire_timeout(Duration::from_secs(5))
            .connect(&cfg.database_url)
            .await
        {
            Ok(p) => break p,
            Err(e) if attempt < 30 => {
                tracing::warn!(attempt, error = %e, "database not reachable yet, retrying in 2s");
                tokio::time::sleep(Duration::from_secs(2)).await;
            }
            Err(e) => {
                eprintln!("fvp-hub: can't connect to the database (DATABASE_URL): {e}");
                std::process::exit(3);
            }
        }
    };

    if let Err(e) = sqlx::migrate!("./migrations").run(&pool).await {
        eprintln!("fvp-hub: database migration failed: {e}");
        std::process::exit(4);
    }
    tracing::info!("database ready, migrations applied");

    let store = storage::ProfileStore::new(cfg.profile_dir.clone());
    if let Err(e) = store.ensure_writable() {
        eprintln!("fvp-hub: can't write to PROFILE_DIR ({}): {e}", store.dir().display());
        std::process::exit(6);
    }
    tracing::info!(dir = %store.dir().display(), "profile storage ready");

    let bind = cfg.bind_addr;
    let cookie_secure = cfg.cookie_secure;
    let site_origin = cfg.site_origin.clone();
    let state = AppState::new(cfg, pool);

    // Housekeeping: forget stale rate-limit records and spent captchas every
    // minute; delete expired sessions every hour.
    {
        let st = state.clone();
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(60));
            let mut n: u64 = 0;
            loop {
                tick.tick().await;
                let now = Instant::now();
                st.login.prune(now);
                st.signup_ip.prune(now);
                st.captcha_spend_ip.prune(now);
                st.challenge_ip.prune(now);
                st.match_ip.prune(now);
                st.upload_limits.prune(now);
                st.used_challenges.prune(unix_now());
                if n % 60 == 0 {
                    match db::delete_expired_sessions(&st.db).await {
                        Ok(k) if k > 0 => tracing::info!(deleted = k, "expired sessions removed"),
                        Ok(_) => {}
                        Err(e) => tracing::warn!(error = %e, "expired-session cleanup failed"),
                    }
                    match db::delete_expired_app_tokens(&st.db).await {
                        Ok(k) if k > 0 => tracing::info!(deleted = k, "expired app sign-ins removed"),
                        Ok(_) => {}
                        Err(e) => tracing::warn!(error = %e, "expired app sign-in cleanup failed"),
                    }
                }
                n += 1;
            }
        });
    }

    let listener = match tokio::net::TcpListener::bind(bind).await {
        Ok(l) => l,
        Err(e) => {
            eprintln!("fvp-hub: can't listen on {bind}: {e}");
            std::process::exit(5);
        }
    };
    tracing::info!(%bind, %site_origin, cookie_secure, "fvp-hub listening");
    axum::serve(listener, app(state).into_make_service_with_connect_info::<SocketAddr>())
        .with_graceful_shutdown(shutdown_signal())
        .await
        .expect("server error");
}

async fn shutdown_signal() {
    let ctrl_c = async {
        let _ = tokio::signal::ctrl_c().await;
    };
    #[cfg(unix)]
    let term = async {
        if let Ok(mut s) = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate()) {
            s.recv().await;
        }
    };
    #[cfg(not(unix))]
    let term = std::future::pending::<()>();
    tokio::select! {
        _ = ctrl_c => {},
        _ = term => {},
    }
    tracing::info!("shutting down");
}

/// Router-level tests that never touch the database (the pool is lazy and
/// these requests are all rejected before any query).
#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{Request, StatusCode};
    use http_body_util::BodyExt;
    use tower::ServiceExt;

    const SITE: &str = "https://freedomvideoplayer.online";

    fn test_app() -> Router {
        let cfg = Config::from_lookup(|k| {
            match k {
                "DATABASE_URL" => Some("postgres://nobody:nothing@127.0.0.1:1/none"),
                "ALTCHA_HMAC_KEY" => Some("0123456789abcdef0123456789abcdef"),
                "SITE_ORIGIN" => Some(SITE),
                _ => None,
            }
            .map(String::from)
        })
        .unwrap();
        let pool = PgPoolOptions::new().connect_lazy(&cfg.database_url).unwrap();
        app(AppState::new(cfg, pool))
    }

    async fn call(req: Request<Body>) -> (StatusCode, axum::http::HeaderMap, serde_json::Value) {
        let res = test_app().oneshot(req).await.unwrap();
        let status = res.status();
        let headers = res.headers().clone();
        let bytes = res.into_body().collect().await.unwrap().to_bytes();
        (status, headers, serde_json::from_slice(&bytes).unwrap_or(serde_json::Value::Null))
    }

    #[tokio::test]
    async fn challenge_endpoint() {
        let (s, h, j) = call(Request::get("/api/captcha/challenge").extension(peer()).body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::OK);
        assert_eq!(h.get(header::CACHE_CONTROL).unwrap(), "no-store");
        assert_eq!(j["algorithm"], "SHA-256");
        assert_eq!(j["maxnumber"], altcha::MAX_NUMBER);
        assert!(j["salt"].as_str().unwrap().contains("?expires="));
        assert_eq!(j["signature"].as_str().unwrap().len(), 64);
    }

    #[tokio::test]
    async fn challenge_endpoint_is_rate_limited_per_ip() {
        let app = test_app();
        let get = |ip: [u8; 4]| {
            Request::get("/api/captcha/challenge")
                .extension(axum::extract::ConnectInfo(SocketAddr::from((ip, 5555))))
                .body(Body::empty())
                .unwrap()
        };
        for _ in 0..state::CHALLENGES_PER_IP {
            assert_eq!(app.clone().oneshot(get([203, 0, 113, 7])).await.unwrap().status(), StatusCode::OK);
        }
        let res = app.clone().oneshot(get([203, 0, 113, 7])).await.unwrap();
        assert_eq!(res.status(), StatusCode::TOO_MANY_REQUESTS);
        assert!(res.headers().get(header::RETRY_AFTER).is_some());
        // Another address is unaffected.
        assert_eq!(app.oneshot(get([203, 0, 113, 8])).await.unwrap().status(), StatusCode::OK);
    }

    #[tokio::test]
    async fn post_without_origin_is_403() {
        let req = Request::post("/api/account/login")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(r#"{"username":"a","password":"b"}"#))
            .unwrap();
        let (s, _, j) = call(req).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert_eq!(j["error"], "forbidden_origin");
    }

    #[tokio::test]
    async fn post_form_encoded_is_403() {
        let req = Request::post("/api/account/logout")
            .header(header::ORIGIN, SITE)
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from("a=b"))
            .unwrap();
        let (s, _, j) = call(req).await;
        assert_eq!(s, StatusCode::FORBIDDEN);
        assert_eq!(j["error"], "forbidden_content_type");
    }

    #[tokio::test]
    async fn me_without_cookie_is_401() {
        let (s, _, j) = call(Request::get("/api/account/me").body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        assert_eq!(j["error"], "unauthorized");
    }

    #[tokio::test]
    async fn oversized_body_is_413_json() {
        let big = format!(r#"{{"username":"{}","password":"x"}}"#, "a".repeat(BODY_LIMIT_BYTES));
        let req = Request::post("/api/account/login")
            .header(header::ORIGIN, SITE)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))))
            .body(Body::from(big))
            .unwrap();
        let (s, _, j) = call(req).await;
        assert_eq!(s, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(j["error"], "payload_too_large");
    }

    #[tokio::test]
    async fn hub_routes_without_db() {
        // Download and upload need a session.
        let (s, _, j) = call(Request::get("/api/profiles/1/download").body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("unauthorized")));
        let req = Request::post("/api/profiles")
            .header(header::ORIGIN, SITE)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555))))
            .body(Body::from(format!(r#"{{"free":"{}"}}"#, "x".repeat(BODY_LIMIT_BYTES * 2))))
            .unwrap();
        let (s, _, _) = call(req).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        // Uploads and deletes obey the CSRF rules.
        let req = Request::post("/api/profiles/1/delete")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(call(req).await.0, StatusCode::FORBIDDEN);
        // Bad ids are 404 before any query.
        let (s, _, j) = call(Request::get("/api/profiles/abc").body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::NOT_FOUND, Some("profile_not_found")));
        let (s, _, j) = call(Request::get("/api/movies/0").body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::NOT_FOUND, Some("movie_not_found")));
        // Empty search is refused before any query.
        let (s, _, j) = call(Request::get("/api/movies/search?q=%20&year=").body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::BAD_REQUEST, Some("query_required")));
        // GET only.
        let (s, _, _) = call(Request::post("/api/hub/recent").header(header::ORIGIN, SITE).header(header::CONTENT_TYPE, "application/json").body(Body::from("{}")).unwrap()).await;
        assert_eq!(s, StatusCode::METHOD_NOT_ALLOWED);
    }

    fn peer() -> axum::extract::ConnectInfo<SocketAddr> {
        axum::extract::ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 5555)))
    }

    #[tokio::test]
    async fn app_endpoints_without_db() {
        // App sign-in needs no Origin (the app has none). An empty username is
        // refused before any query, with the generic error.
        let req = Request::post("/api/app/login")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(peer())
            .body(Body::from(r#"{"username":"","password":"x","device_name":"PC"}"#))
            .unwrap();
        let (s, _, j) = call(req).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("wrong_credentials")));
        assert!(j.get("token").is_none());
        // ...but it still has to be JSON.
        let req = Request::post("/api/app/login")
            .header(header::CONTENT_TYPE, "text/plain")
            .extension(peer())
            .body(Body::from("x"))
            .unwrap();
        assert_eq!(call(req).await.2["error"], "forbidden_content_type");

        // Matching: no Origin, no account; a bad fingerprint is refused before any query.
        let req = Request::post("/api/match")
            .header(header::CONTENT_TYPE, "application/json")
            .extension(peer())
            .body(Body::from(r#"{"duration_ms":0,"container":"","codec":"","phash_samples":[]}"#))
            .unwrap();
        let (s, _, j) = call(req).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::BAD_REQUEST, Some("invalid_fingerprint")));

        // A malformed bearer token is 401, and it skips the Origin check (not 403).
        let bad = "Bearer not-a-token";
        let (s, _, j) = call(Request::get("/api/account/me").header(header::AUTHORIZATION, bad).body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::UNAUTHORIZED, Some("unauthorized")));
        let req = Request::post("/api/profiles")
            .header(header::AUTHORIZATION, bad)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(peer())
            .body(Body::from(r#"{"free":"x"}"#))
            .unwrap();
        assert_eq!(call(req).await.0, StatusCode::UNAUTHORIZED);
        let (s, _, _) = call(Request::get("/api/profiles/1/download").header(header::AUTHORIZATION, bad).body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
        let req = Request::post("/api/app/logout")
            .header(header::AUTHORIZATION, bad)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from("{}"))
            .unwrap();
        assert_eq!(call(req).await.0, StatusCode::UNAUTHORIZED);
        // Without a token, app logout is an ordinary POST: Origin required.
        let req = Request::post("/api/app/logout").header(header::CONTENT_TYPE, "application/json").body(Body::from("{}")).unwrap();
        assert_eq!(call(req).await.2["error"], "forbidden_origin");

        // Account management never takes a bearer token, even a well-formed one.
        let good = format!("Bearer {}", cookie::new_token());
        let req = Request::post("/api/account/password")
            .header(header::AUTHORIZATION, &good)
            .header(header::CONTENT_TYPE, "application/json")
            .extension(peer())
            .body(Body::from(r#"{"current_password":"a","new_password":"b"}"#))
            .unwrap();
        let (s, _, j) = call(req).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::FORBIDDEN, Some("browser_only")));
        let (s, _, j) = call(Request::get("/api/account/apps").header(header::AUTHORIZATION, &good).body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::FORBIDDEN, Some("browser_only")));
        // The website's list of app sign-ins needs the session cookie.
        let (s, _, _) = call(Request::get("/api/account/apps").body(Body::empty()).unwrap()).await;
        assert_eq!(s, StatusCode::UNAUTHORIZED);
    }

    #[tokio::test]
    async fn unknown_route_and_wrong_method_are_json() {
        let (s, _, j) = call(Request::get("/api/nope").body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::NOT_FOUND, Some("not_found")));
        let (s, _, j) = call(Request::get("/api/account/login").body(Body::empty()).unwrap()).await;
        assert_eq!((s, j["error"].as_str()), (StatusCode::METHOD_NOT_ALLOWED, Some("method_not_allowed")));
    }
}
