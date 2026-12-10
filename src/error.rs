use axum::{
    http::StatusCode,
    response::{IntoResponse, Response},
    Json,
};
use serde_json::json;
use thiserror::Error;

/// Application-specific errors
#[derive(Error, Debug)]
pub enum ProxyError {
    /// Configuration error — reserved for future config validation
    /// Tracking: Future integration for config validation (PHASE 3.5)
    #[allow(dead_code)]
    #[error("Configuration error: {0}")]
    Config(String),

    #[error("Request transformation error: {0}")]
    Transform(String),

    #[error("Upstream API error: {0}")]
    Upstream(String),

    /// Issue #59: second field is a suggested `retry-after` in seconds, scaled to how
    /// backed up the model's queue was at rejection time. `None` falls back to the
    /// default floor in `IntoResponse`.
    #[error("Service overloaded: {0}")]
    Overloaded(String, Option<u64>),

    #[error("Serialization error: {0}")]
    Serialization(#[from] serde_json::Error),

    #[error("HTTP error: {0}")]
    Http(#[from] reqwest::Error),

    /// Internal error — reserved for unexpected internal failures
    /// Tracking: Future integration for internal error handling (PHASE 3.5)
    #[allow(dead_code)]
    #[error("Internal error: {0}")]
    Internal(String),

    #[error("WebFetch error: {0}")]
    WebFetch(String),

    /// v6.1: Context overflow — returns 400 so CC does NOT retry
    #[error("Context overflow: {0}")]
    ContextOverflow(String),

    /// v0.11.0: Stream interrupted — NIM stopped sending chunks
    /// Tracking: Future integration for stream timeout handling (PHASE 3.5)
    #[allow(dead_code)]
    #[error("Stream timeout: {0}")]
    StreamTimeout(String),

    /// v0.11.0: Buffer overflow — SSE buffer exceeded safety limit
    /// Tracking: Future integration for buffer overflow handling (PHASE 3.5)
    #[allow(dead_code)]
    #[error("Buffer overflow: {0}")]
    BufferOverflow(String),

    /// Request body exceeded the configured limit, rejected before parsing/upstream.
    #[error("Request body too large: {0}")]
    RequestTooLarge(String),
}

/// Map HTTP status to Anthropic-native error type.
/// CC uses these types to decide retry behaviour:
///   - "rate_limit_error" -> CC retries internally
///   - "overloaded_error" -> CC retries internally
///   - "api_error" -> CC retries internally
///   - Others -> CC shows error to user
pub(crate) fn anthropic_error_type(status: StatusCode) -> &'static str {
    match status.as_u16() {
        400 => "invalid_request_error",
        401 => "authentication_error",
        402 => "billing_error",
        403 => "permission_error",
        404 => "not_found_error",
        413 => "request_too_large",
        429 => "rate_limit_error",
        500 | 502 | 504 => "api_error",
        503 | 529 => "overloaded_error",
        _ => "api_error",
    }
}

impl IntoResponse for ProxyError {
    fn into_response(self) -> Response {
        let (status, error_message, retry_after_override) = match self {
            ProxyError::Config(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg, None),
            ProxyError::Transform(msg) => (StatusCode::BAD_REQUEST, msg, None),
            ProxyError::Upstream(msg) => (StatusCode::BAD_GATEWAY, msg, None),
            // Issue #59: retry_after scales with observed queue depth; falls back to the
            // default floor below when not provided.
            ProxyError::Overloaded(msg, retry_after) => {
                (StatusCode::SERVICE_UNAVAILABLE, msg, retry_after)
            }
            ProxyError::Serialization(err) => {
                (StatusCode::BAD_REQUEST, format!("JSON error: {}", err), None)
            }
            ProxyError::Http(err) => {
                (StatusCode::BAD_GATEWAY, format!("HTTP error: {}", err), None)
            }
            ProxyError::Internal(msg) => (StatusCode::INTERNAL_SERVER_ERROR, msg, None),
            ProxyError::WebFetch(msg) => (StatusCode::BAD_GATEWAY, msg, None),
            // v6.1: 400 so CC treats it as non-retriable -> immediate /compact feedback
            ProxyError::ContextOverflow(msg) => (StatusCode::BAD_REQUEST, msg, None),
            // v0.11.0: Stream timeout -> 504 Gateway Timeout (retryable)
            ProxyError::StreamTimeout(msg) => (StatusCode::GATEWAY_TIMEOUT, msg, None),
            // v0.11.0: Buffer overflow -> 502 Bad Gateway (retryable)
            ProxyError::BufferOverflow(msg) => (StatusCode::BAD_GATEWAY, msg, None),
            ProxyError::RequestTooLarge(msg) => (StatusCode::PAYLOAD_TOO_LARGE, msg, None),
        };

        // Anthropic-native response format — CC recognizes these error types
        let body = Json(json!({
            "type": "error",
            "error": {
                "type": anthropic_error_type(status),
                "message": error_message,
            }
        }));

        // ╔══════════════════════════════════════════════════════════════╗
        // ║ P2: x-should-retry + retry-after headers for CC SDK        ║
        // ║ CC's SDK checks x-should-retry BEFORE status code.         ║
        // ║ Without this, SDK retries blindly based on status alone.    ║
        // ╚══════════════════════════════════════════════════════════════╝
        let status_u16 = status.as_u16();
        let should_retry = matches!(status_u16, 429 | 500 | 502 | 503 | 504 | 529);

        let mut response = (status, body).into_response();
        let headers = response.headers_mut();

        // x-should-retry: CC SDK's highest-priority retry signal
        headers
            .insert("x-should-retry", if should_retry { "true" } else { "false" }.parse().unwrap());

        // retry-after: backoff hint for rate-limited or overloaded responses
        match status_u16 {
            429 => {
                headers.insert("retry-after", "10".parse().unwrap());
            }
            503 | 529 => {
                // Issue #59: use the queue-depth-scaled suggestion when the error carried
                // one (Overloaded from acquire_model_permit); otherwise keep the old flat 5s.
                let secs = retry_after_override.unwrap_or(5);
                if let Ok(v) = secs.to_string().parse() {
                    headers.insert("retry-after", v);
                }
            }
            _ => {}
        }

        response
    }
}

/// Map Axum's JSON extractor rejection to an Anthropic-shaped proxy error.
/// Without this, invalid/oversized bodies bypass NIG and CC receives plain-text
/// 400/413/422 responses it cannot classify.
pub(crate) fn json_rejection_to_proxy_error(
    rejection: axum::extract::rejection::JsonRejection,
) -> ProxyError {
    use axum::extract::rejection::JsonRejection;
    match rejection {
        JsonRejection::BytesRejection(err) if err.status() == StatusCode::PAYLOAD_TOO_LARGE => {
            ProxyError::RequestTooLarge(format!(
                "{err} (raise MAX_REQUEST_BODY_BYTES if this context is legitimate)"
            ))
        }
        other => ProxyError::Transform(format!("Invalid JSON request: {other}")),
    }
}

/// Map Axum's body-buffering rejection (the `Bytes` extractor the main proxy route
/// uses so the native Anthropic passthrough keeps the original body) to the same
/// Anthropic-shaped errors as [`json_rejection_to_proxy_error`].
pub(crate) fn bytes_rejection_to_proxy_error(
    rejection: axum::extract::rejection::BytesRejection,
) -> ProxyError {
    if rejection.status() == StatusCode::PAYLOAD_TOO_LARGE {
        ProxyError::RequestTooLarge(format!(
            "{rejection} (raise MAX_REQUEST_BODY_BYTES if this context is legitimate)"
        ))
    } else {
        ProxyError::Transform(format!("Invalid request body: {rejection}"))
    }
}

/// Result type for proxy operations
pub type ProxyResult<T> = Result<T, ProxyError>;

#[cfg(test)]
#[path = "error_test.rs"]
mod error_test;
