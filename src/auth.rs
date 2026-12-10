//! Optional token authentication for the client and admin listeners (SEC-05).

use axum::{
    body::Body,
    extract::State,
    http::{HeaderMap, Request, StatusCode},
    middleware::Next,
    response::{IntoResponse, Response},
};
use serde_json::json;

use crate::config::SharedConfig;

/// Which listener's token this middleware enforces.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum TokenScope {
    Client,
    Admin,
}

/// Per-request auth state. Holds the shared config (not a token copy) so a
/// hot-reload of `CLIENT_AUTH_TOKEN` / `ADMIN_AUTH_TOKEN` takes effect on the
/// next request instead of being frozen into the router at startup (COR-16).
#[derive(Clone)]
pub(crate) struct AuthState {
    pub(crate) config: SharedConfig,
    pub(crate) scope: TokenScope,
}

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

/// Axum middleware: 401 unless the request carries the token currently
/// configured for this listener (read from the shared config on every request).
pub(crate) async fn require_token(
    State(state): State<AuthState>,
    request: Request<Body>,
    next: Next,
) -> Response {
    // Health is a liveness probe and stays unauthenticated on both listeners.
    if request.uri().path() == "/health" {
        return next.run(request).await;
    }
    let expected = {
        let config = state.config.load();
        match state.scope {
            TokenScope::Client => config.client_auth_token.clone(),
            TokenScope::Admin => config.admin_auth_token.clone(),
        }
    };
    let Some(expected) = expected else {
        return next.run(request).await;
    };
    if authorized(request.headers(), &expected) {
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

    fn shared(config: crate::config::Config) -> SharedConfig {
        std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(config))
    }

    fn test_app(config: SharedConfig, scope: TokenScope) -> axum::Router {
        use axum::routing::get;
        axum::Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(AuthState { config, scope }, require_token))
    }

    async fn status(app: axum::Router, token: Option<&str>) -> StatusCode {
        use tower::ServiceExt;
        let mut request = axum::http::Request::builder().uri("/");
        if let Some(token) = token {
            request = request.header("x-api-key", token);
        }
        app.oneshot(request.body(Body::empty()).unwrap()).await.unwrap().status()
    }

    #[tokio::test]
    async fn client_token_requirement_follows_the_shared_config() {
        let config = shared(crate::config::Config::minimal_for_tests());
        let app = test_app(config.clone(), TokenScope::Client);
        assert_eq!(status(app.clone(), None).await, StatusCode::OK, "auth is off by default");

        let mut enabled = crate::config::Config::minimal_for_tests();
        enabled.client_auth_token = Some("client-one".to_string());
        config.store(std::sync::Arc::new(enabled));
        assert_eq!(status(app.clone(), None).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(app.clone(), Some("wrong")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(app.clone(), Some("client-one")).await, StatusCode::OK);

        // Rotation: the old token is revoked, the new one accepted, no restart.
        let mut rotated = crate::config::Config::minimal_for_tests();
        rotated.client_auth_token = Some("client-two".to_string());
        config.store(std::sync::Arc::new(rotated));
        assert_eq!(status(app.clone(), Some("client-one")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(app, Some("client-two")).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn admin_scope_reads_only_the_admin_token() {
        let mut config = crate::config::Config::minimal_for_tests();
        config.client_auth_token = Some("client".to_string());
        config.admin_auth_token = Some("admin".to_string());
        let app = test_app(shared(config), TokenScope::Admin);
        assert_eq!(status(app.clone(), Some("client")).await, StatusCode::UNAUTHORIZED);
        assert_eq!(status(app, Some("admin")).await, StatusCode::OK);
    }

    #[tokio::test]
    async fn health_stays_open_even_with_a_token() {
        use axum::routing::get;
        use tower::ServiceExt;
        let mut config = crate::config::Config::minimal_for_tests();
        config.client_auth_token = Some("client".to_string());
        let shared = shared(config);
        let app = axum::Router::new().route("/health", get(|| async { "OK" })).layer(
            axum::middleware::from_fn_with_state(
                AuthState { config: shared, scope: TokenScope::Client },
                require_token,
            ),
        );
        let response = app
            .oneshot(axum::http::Request::builder().uri("/health").body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::OK);
    }
}
