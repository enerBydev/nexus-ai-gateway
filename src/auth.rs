//! Optional token authentication for the client and admin listeners (SEC-05).

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;

/// Compare secrets without an early exit on the first differing byte.
pub(crate) fn constant_time_eq(a: &str, b: &str) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.as_bytes().iter().zip(b.as_bytes()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Token presented by a client: `x-api-key` (Claude Code) or `Authorization: Bearer`.
pub(crate) fn presented_token(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-api-key")
        .and_then(|value| value.to_str().ok())
        .map(str::trim)
        .filter(|token| !token.is_empty())
        .or_else(|| {
            headers
                .get("authorization")
                .and_then(|value| value.to_str().ok())
                .and_then(|value| value.strip_prefix("Bearer "))
                .map(str::trim)
                .filter(|token| !token.is_empty())
        })
}

pub(crate) fn authorized(headers: &HeaderMap, expected: &str) -> bool {
    presented_token(headers).is_some_and(|token| constant_time_eq(token, expected))
}

/// A non-loopback admin listener must never be exposed without a token.
pub(crate) fn admin_bind_requires_token(addr: &str, token: Option<&str>) -> bool {
    let loopback =
        addr.trim().parse::<std::net::IpAddr>().map(|ip| ip.is_loopback()).unwrap_or(false);
    !loopback && token.is_none()
}

/// Axum middleware: 401 unless the request carries the configured token.
pub(crate) async fn require_token(
    State(expected): State<String>,
    request: Request<Body>,
    next: Next,
) -> Response {
    // Health is a liveness probe and stays unauthenticated on both listeners.
    if request.uri().path() == "/health" || authorized(request.headers(), &expected) {
        return next.run(request).await;
    }
    (
        StatusCode::UNAUTHORIZED,
        axum::Json(json!({
            "type": "error",
            "error": {
                "type": "authentication_error",
                "message": "Invalid or missing API token"
            }
        })),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;

    fn headers(pairs: &[(&'static str, &str)]) -> HeaderMap {
        let mut headers = HeaderMap::new();
        for (name, value) in pairs {
            headers.insert(*name, HeaderValue::from_str(value).unwrap());
        }
        headers
    }

    #[test]
    fn constant_time_eq_matches_only_equal_values() {
        assert!(constant_time_eq("secret", "secret"));
        assert!(!constant_time_eq("secret", "secreT"));
        assert!(!constant_time_eq("secret", "secret-longer"));
        assert!(constant_time_eq("", ""));
    }

    #[test]
    fn presented_token_reads_api_key_or_bearer() {
        assert_eq!(presented_token(&headers(&[("x-api-key", "abc")])), Some("abc"));
        assert_eq!(presented_token(&headers(&[("authorization", "Bearer xyz")])), Some("xyz"));
        assert_eq!(presented_token(&headers(&[("authorization", "Basic xyz")])), None);
        assert_eq!(presented_token(&HeaderMap::new()), None);
    }

    #[test]
    fn authorized_requires_the_exact_token() {
        let headers = headers(&[("x-api-key", "right")]);
        assert!(authorized(&headers, "right"));
        assert!(!authorized(&headers, "wrong"));
        assert!(!authorized(&HeaderMap::new(), "right"));
    }

    #[test]
    fn non_loopback_admin_requires_token() {
        assert!(!admin_bind_requires_token("127.0.0.1", None));
        assert!(!admin_bind_requires_token("::1", None));
        assert!(admin_bind_requires_token("0.0.0.0", None));
        assert!(!admin_bind_requires_token("0.0.0.0", Some("token")));
    }
}
