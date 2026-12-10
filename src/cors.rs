//! Hot-reloadable CORS for the main listener (COR-16).
//!
//! The policy lives in the shared config snapshot, so a reload changes the
//! allowed origins without rebuilding the router. The default (empty list) is
//! the historical localhost-only policy.

use axum::extract::{Request, State};
use axum::http::{header, HeaderValue, Method, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::config::SharedConfig;

/// Historical default when `CORS_ALLOWED_ORIGINS` is unset.
const DEFAULT_ORIGIN: &str = "http://localhost:8315";

fn origin_allowed(origin: &str, configured: &[String]) -> bool {
    if configured.is_empty() {
        origin == DEFAULT_ORIGIN
    } else {
        configured.iter().any(|allowed| allowed == origin)
    }
}

/// Apply the current CORS policy: preflights are answered directly, normal
/// responses get `Access-Control-Allow-Origin` only when the origin is allowed.
pub async fn cors_middleware(
    State(config): State<SharedConfig>,
    request: Request,
    next: Next,
) -> Response {
    let origin = request
        .headers()
        .get(header::ORIGIN)
        .and_then(|value| value.to_str().ok())
        .map(str::to_string);
    let allowed = {
        let config = config.load();
        origin
            .as_deref()
            .filter(|origin| origin_allowed(origin, &config.cors_allowed_origins))
            .map(str::to_string)
    };

    let preflight = request.method() == Method::OPTIONS
        && request.headers().contains_key(header::ACCESS_CONTROL_REQUEST_METHOD);
    if preflight {
        let requested_method =
            request.headers().get(header::ACCESS_CONTROL_REQUEST_METHOD).cloned();
        let requested_headers =
            request.headers().get(header::ACCESS_CONTROL_REQUEST_HEADERS).cloned();
        let mut response = StatusCode::NO_CONTENT.into_response();
        let headers = response.headers_mut();
        headers.append(header::VARY, HeaderValue::from_static("Origin"));
        if let Some(origin) = allowed.and_then(|origin| HeaderValue::from_str(&origin).ok()) {
            headers.insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_METHODS,
                requested_method.unwrap_or_else(|| HeaderValue::from_static("*")),
            );
            headers.insert(
                header::ACCESS_CONTROL_ALLOW_HEADERS,
                requested_headers.unwrap_or_else(|| HeaderValue::from_static("*")),
            );
        }
        return response;
    }

    let has_origin = origin.is_some();
    let mut response = next.run(request).await;
    if has_origin {
        response.headers_mut().append(header::VARY, HeaderValue::from_static("Origin"));
    }
    if let Some(origin) = allowed.and_then(|origin| HeaderValue::from_str(&origin).ok()) {
        response.headers_mut().insert(header::ACCESS_CONTROL_ALLOW_ORIGIN, origin);
    }
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::body::Body;
    use axum::http::Request as HttpRequest;
    use axum::routing::get;
    use axum::Router;
    use std::sync::Arc;
    use tower::ServiceExt;

    fn shared(config: Config) -> SharedConfig {
        Arc::new(arc_swap::ArcSwap::from_pointee(config))
    }

    fn app(config: SharedConfig) -> Router {
        Router::new()
            .route("/", get(|| async { "ok" }))
            .layer(axum::middleware::from_fn_with_state(config, cors_middleware))
    }

    async fn send(
        app: Router,
        origin: Option<&str>,
        preflight: bool,
    ) -> axum::http::Response<Body> {
        let mut request =
            HttpRequest::builder().method(if preflight { "OPTIONS" } else { "GET" }).uri("/");
        if let Some(origin) = origin {
            request = request.header(header::ORIGIN, origin);
        }
        if preflight {
            request = request
                .header(header::ACCESS_CONTROL_REQUEST_METHOD, "POST")
                .header(header::ACCESS_CONTROL_REQUEST_HEADERS, "x-api-key, content-type");
        }
        app.oneshot(request.body(Body::empty()).unwrap()).await.unwrap()
    }

    fn allow_origin(response: &axum::http::Response<Body>) -> Option<&str> {
        response.headers().get(header::ACCESS_CONTROL_ALLOW_ORIGIN).and_then(|v| v.to_str().ok())
    }

    #[tokio::test]
    async fn default_policy_is_localhost_only() {
        let config = shared(Config::minimal_for_tests());
        let allowed = send(app(config.clone()), Some(DEFAULT_ORIGIN), false).await;
        assert_eq!(allow_origin(&allowed), Some(DEFAULT_ORIGIN));
        let denied = send(app(config), Some("http://evil.example"), false).await;
        assert_eq!(allow_origin(&denied), None);
    }

    #[tokio::test]
    async fn reload_changes_the_allowed_origin_without_rebuilding_the_router() {
        let config = shared(Config::minimal_for_tests());
        let router = app(config.clone());
        let before = send(router.clone(), Some(DEFAULT_ORIGIN), false).await;
        assert_eq!(allow_origin(&before), Some(DEFAULT_ORIGIN));

        let mut next = Config::minimal_for_tests();
        next.cors_allowed_origins = vec!["http://new.example".to_string()];
        config.store(Arc::new(next));

        let old = send(router.clone(), Some(DEFAULT_ORIGIN), false).await;
        assert_eq!(allow_origin(&old), None, "the old origin must stop being allowed");
        let new = send(router, Some("http://new.example"), false).await;
        assert_eq!(allow_origin(&new), Some("http://new.example"));
    }

    #[tokio::test]
    async fn preflight_echoes_the_requested_method_and_headers() {
        let mut config = Config::minimal_for_tests();
        config.cors_allowed_origins = vec!["http://app.example".to_string()];
        let response = send(app(shared(config)), Some("http://app.example"), true).await;
        assert_eq!(response.status(), StatusCode::NO_CONTENT);
        assert_eq!(allow_origin(&response), Some("http://app.example"));
        assert_eq!(response.headers()[header::ACCESS_CONTROL_ALLOW_METHODS], "POST");
        assert_eq!(
            response.headers()[header::ACCESS_CONTROL_ALLOW_HEADERS],
            "x-api-key, content-type"
        );
    }
}
