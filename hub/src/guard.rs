//! Request guards: CSRF (Origin + JSON content type) and client IP.

use std::net::{IpAddr, SocketAddr};

use axum::extract::{ConnectInfo, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::error::ApiError;
use crate::state::AppState;

/// Paths the desktop app POSTs to before it has a token (or without one):
/// app sign-in (the token comes back in the body, no cookie is set) and the
/// read-only fingerprint match. Exempt from the Origin check only.
pub const ORIGIN_EXEMPT_PATHS: &[&str] = &["/api/app/login", "/api/match"];

/// Every state-changing request must be `Content-Type: application/json`
/// and carry `Origin` equal to SITE_ORIGIN. Otherwise 403.
///
/// `origin_exempt`: the request uses bearer-token auth (the desktop app), or
/// goes to one of `ORIGIN_EXEMPT_PATHS`. CSRF needs a browser that attaches
/// credentials by itself; a bearer token is never attached automatically
/// (and a cross-site page can't add an `Authorization` header without a CORS
/// preflight, which this API never approves). The JSON rule still applies.
pub fn csrf_check(
    method: &Method,
    content_type: Option<&str>,
    origin: Option<&str>,
    site_origin: &str,
    origin_exempt: bool,
) -> Result<(), ApiError> {
    if matches!(*method, Method::GET | Method::HEAD | Method::OPTIONS) {
        return Ok(());
    }
    if !origin_exempt && origin != Some(site_origin) {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden_origin",
            "This request must come from the FVP website.",
        ));
    }
    let is_json = content_type
        .and_then(|ct| ct.split(';').next())
        .is_some_and(|mime| mime.trim().eq_ignore_ascii_case("application/json"));
    if !is_json {
        return Err(ApiError::new(
            StatusCode::FORBIDDEN,
            "forbidden_content_type",
            "Send the request body as JSON (Content-Type: application/json).",
        ));
    }
    Ok(())
}

pub async fn csrf(State(st): State<AppState>, req: Request, next: Next) -> Response {
    let h = req.headers();
    let ct = h.get(header::CONTENT_TYPE).and_then(|v| v.to_str().ok());
    let origin = h.get(header::ORIGIN).and_then(|v| v.to_str().ok());
    let exempt = crate::app_auth::has_bearer_scheme(h) || ORIGIN_EXEMPT_PATHS.contains(&req.uri().path());
    if let Err(e) = csrf_check(req.method(), ct, origin, &st.cfg.site_origin, exempt) {
        return e.into_response();
    }
    next.run(req).await
}

/// Addresses we accept `X-Forwarded-For` from: the website's nginx reaches us
/// over the private Docker network. Anything else (a direct public hit) is
/// taken at face value.
pub fn is_trusted_proxy(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => v4.is_loopback() || v4.is_private(),
        IpAddr::V6(v6) => {
            if let Some(v4) = v6.to_ipv4_mapped() {
                return v4.is_loopback() || v4.is_private();
            }
            v6.is_loopback() || (v6.segments()[0] & 0xfe00) == 0xfc00
        }
    }
}

/// Client IP. Trusts only the LAST `X-Forwarded-For` entry (the one our nginx
/// wrote), and only when the TCP peer is a trusted proxy. Our nginx sets that
/// header to its own `$remote_addr` after resolving the real client with the
/// realip module, so there is exactly one entry in practice.
pub fn client_ip(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    if !is_trusted_proxy(peer) {
        return peer;
    }
    headers
        .get_all("x-forwarded-for")
        .iter()
        .filter_map(|v| v.to_str().ok())
        .last()
        .and_then(|v| v.rsplit(',').next())
        .and_then(|s| s.trim().parse::<IpAddr>().ok())
        .unwrap_or(peer)
}

pub fn client_ip_from(ci: &ConnectInfo<SocketAddr>, headers: &HeaderMap) -> IpAddr {
    client_ip(ci.0.ip(), headers)
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    const SITE: &str = "https://freedomvideoplayer.online";

    #[test]
    fn csrf_rules() {
        let json = Some("application/json");
        assert!(csrf_check(&Method::GET, None, None, SITE, false).is_ok());
        assert!(csrf_check(&Method::POST, json, Some(SITE), SITE, false).is_ok());
        assert!(csrf_check(&Method::POST, Some("application/json; charset=utf-8"), Some(SITE), SITE, false).is_ok());

        let e = csrf_check(&Method::POST, json, None, SITE, false).unwrap_err();
        assert_eq!((e.status, e.code), (StatusCode::FORBIDDEN, "forbidden_origin"));
        let e = csrf_check(&Method::POST, json, Some("https://evil.example"), SITE, false).unwrap_err();
        assert_eq!(e.code, "forbidden_origin");
        let e = csrf_check(&Method::POST, json, Some("https://freedomvideoplayer.online.evil.example"), SITE, false).unwrap_err();
        assert_eq!(e.code, "forbidden_origin");
        let e = csrf_check(&Method::POST, Some("text/plain"), Some(SITE), SITE, false).unwrap_err();
        assert_eq!((e.status, e.code), (StatusCode::FORBIDDEN, "forbidden_content_type"));
        let e = csrf_check(&Method::POST, Some("application/x-www-form-urlencoded"), Some(SITE), SITE, false).unwrap_err();
        assert_eq!(e.code, "forbidden_content_type");
        assert!(csrf_check(&Method::DELETE, None, Some(SITE), SITE, false).is_err());
    }

    #[test]
    fn bearer_requests_skip_origin_but_not_json() {
        let json = Some("application/json");
        // The desktop app sends no Origin.
        assert!(csrf_check(&Method::POST, json, None, SITE, true).is_ok());
        assert!(csrf_check(&Method::POST, json, Some("https://evil.example"), SITE, true).is_ok());
        let e = csrf_check(&Method::POST, Some("text/plain"), None, SITE, true).unwrap_err();
        assert_eq!(e.code, "forbidden_content_type");
        assert_eq!(csrf_check(&Method::POST, None, None, SITE, true).unwrap_err().code, "forbidden_content_type");
    }

    fn xff(v: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert("x-forwarded-for", HeaderValue::from_str(v).unwrap());
        h
    }

    #[test]
    fn client_ip_from_trusted_proxy_uses_last_hop() {
        let nginx: IpAddr = "10.0.1.5".parse().unwrap();
        assert_eq!(client_ip(nginx, &xff("203.0.113.9")), "203.0.113.9".parse::<IpAddr>().unwrap());
        // a spoofed leading entry is ignored; only the last (written by nginx) counts
        assert_eq!(client_ip(nginx, &xff("1.1.1.1, 203.0.113.9")), "203.0.113.9".parse::<IpAddr>().unwrap());
        assert_eq!(client_ip(nginx, &HeaderMap::new()), nginx);
        assert_eq!(client_ip(nginx, &xff("garbage")), nginx);
    }

    #[test]
    fn client_ip_ignores_header_from_public_peer() {
        let public: IpAddr = "198.51.100.7".parse().unwrap();
        assert_eq!(client_ip(public, &xff("10.0.0.1")), public);
    }

    #[test]
    fn trusted_ranges() {
        for ip in ["127.0.0.1", "10.0.0.1", "172.18.0.3", "192.168.1.1", "::1", "fd00::1", "::ffff:10.0.0.2"] {
            assert!(is_trusted_proxy(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["8.8.8.8", "172.32.0.1", "2001:db8::1"] {
            assert!(!is_trusted_proxy(ip.parse().unwrap()), "{ip}");
        }
    }
}
