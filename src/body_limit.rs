//! Hot-reloadable request body limit (COR-16).
//!
//! The limit is read from the shared config snapshot for every request, so a
//! reload changes it without rebuilding the router. The body is buffered here
//! (the proxy's JSON extractor buffers it anyway) and handed downstream intact;
//! the extractor's static `DefaultBodyLimit` is disabled on these routes so it
//! cannot shadow the dynamic value.

use axum::body::{to_bytes, Body};
use axum::extract::{Request, State};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};

use crate::config::SharedConfig;
use crate::error::ProxyError;

/// Whether the error came from the byte limit rather than a broken body.
fn is_length_limit(err: &axum::Error) -> bool {
    let mut source: Option<&(dyn std::error::Error + 'static)> = Some(err);
    while let Some(current) = source {
        if current.is::<http_body_util::LengthLimitError>() {
            return true;
        }
        source = current.source();
    }
    false
}

/// Enforce `MAX_REQUEST_BODY_BYTES` from the current config snapshot.
pub async fn enforce_body_limit(
    State(config): State<SharedConfig>,
    request: Request,
    next: Next,
) -> Response {
    let limit = config.load().max_request_body_bytes;
    let (parts, body) = request.into_parts();
    match to_bytes(body, limit).await {
        Ok(bytes) => next.run(Request::from_parts(parts, Body::from(bytes))).await,
        Err(err) if is_length_limit(&err) => ProxyError::RequestTooLarge(format!(
            "request body exceeds MAX_REQUEST_BODY_BYTES={limit} (raise it in the config file and reload if this context is legitimate)"
        ))
        .into_response(),
        Err(err) => {
            ProxyError::Transform(format!("failed to read request body: {err}")).into_response()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use axum::http::{Request as HttpRequest, StatusCode};
    use axum::routing::post;
    use axum::Router;
    use std::sync::Arc;
    use tower::ServiceExt;

    async fn echo(body: String) -> String {
        body
    }

    fn shared(config: Config) -> SharedConfig {
        Arc::new(arc_swap::ArcSwap::from_pointee(config))
    }

    fn app(config: SharedConfig) -> Router {
        Router::new()
            .route("/", post(echo))
            .layer(axum::middleware::from_fn_with_state(config, enforce_body_limit))
    }

    async fn send(app: Router, body: String) -> (StatusCode, String) {
        let response = app
            .oneshot(HttpRequest::builder().method("POST").uri("/").body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, String::from_utf8_lossy(&bytes).to_string())
    }

    #[tokio::test]
    async fn limit_follows_the_shared_config() {
        let config = shared(Config::minimal_for_tests());
        let big = "x".repeat(2048);
        assert_eq!(send(app(config.clone()), big.clone()).await.0, StatusCode::OK);

        let mut small = Config::minimal_for_tests();
        small.max_request_body_bytes = 1024;
        config.store(Arc::new(small));
        assert_eq!(
            send(app(config.clone()), big.clone()).await.0,
            StatusCode::PAYLOAD_TOO_LARGE,
            "a reloaded (smaller) limit must apply immediately"
        );

        let mut large = Config::minimal_for_tests();
        large.max_request_body_bytes = 4096;
        config.store(Arc::new(large));
        assert_eq!(
            send(app(config), big).await.0,
            StatusCode::OK,
            "a reloaded (larger) limit must apply immediately"
        );
    }

    #[tokio::test]
    async fn rejection_is_anthropic_shaped() {
        let mut config = Config::minimal_for_tests();
        config.max_request_body_bytes = 1024;
        let (status, body) = send(app(shared(config)), "x".repeat(2048)).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        let parsed: serde_json::Value = serde_json::from_str(&body).expect("JSON error body");
        assert_eq!(parsed["type"], "error");
        assert_eq!(parsed["error"]["type"], "request_too_large");
    }
}
