//! COR-07 (front A): native Anthropic Messages passthrough.
//!
//! When the routed upstream is [`UpstreamType::Anthropic`], NEXUS must behave like
//! the Anthropic Messages API instead of translating to/from the OpenAI dialect:
//!
//! - the request body is the client's original JSON with only `model` replaced by
//!   the routed target model (server tools, thinking, `cache_control`,
//!   `context_management`, metadata and unknown future fields all survive);
//! - the request goes to `{base}/v1/messages` with `x-api-key`,
//!   `anthropic-version` and `anthropic-beta` (no Bearer token);
//! - the response is relayed event by event. The only rewrite is
//!   `message_start.message.model`, restored to the client alias so model
//!   identity is preserved. Every other event (server-tool blocks, thinking
//!   deltas, signature deltas, cache usage, errors, unknown future events) is
//!   forwarded verbatim;
//! - native error envelopes are relayed with their original status instead of
//!   being collapsed into a generic 502.
//!
//! The full rationale and the rejected alternatives are in
//! `design/COR-07-anthropic-passthrough.md`.

use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use reqwest::Client;
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::error::{ProxyError, ProxyResult};
use crate::models::anthropic;
use crate::provider::router::AttemptHeaders;
use crate::provider::{build_provider, Credentials, TargetKey, UpstreamProvider};
use crate::proxy::classify::{delay_with_jitter, ErrorClass};
use crate::proxy::concurrency::{acquire_model_permit, insert_ratelimit_headers, ModelSemaphores};
use crate::proxy::headers::ClientHeaders;
use crate::proxy::retry::{
    first_byte_retry_delay_ms, first_byte_timeout_secs, resolve_chunk_timeout, MAX_SSE_BUFFER,
};
use crate::proxy::sse::{SseEvent, SseParser};

/// Native keep-alive event. Anthropic's own streams use `ping`, so a relayed
/// stream stays protocol-native even when NEXUS has to fill an idle gap.
pub(crate) const KEEPALIVE_EVENT: &str = "event: ping\ndata: {\"type\":\"ping\"}\n\n";

// ═══════════════════════════════════════════════════════════════════════════════
// Pure request helpers
// ═══════════════════════════════════════════════════════════════════════════════

/// Build the native request body: the client's original JSON with only `model`
/// replaced by the routed target model.
///
/// Working from the raw bytes (not the typed [`anthropic::AnthropicRequest`]) is what
/// keeps fields the typed model does not know: `citations` on text blocks,
/// `cache_control` on tool_use/tool_result/image blocks, unknown future block types,
/// etc.
pub(crate) fn prepare_request_body(raw: &[u8], target_model: &str) -> ProxyResult<Value> {
    let mut value: Value = serde_json::from_slice(raw)
        .map_err(|e| ProxyError::Transform(format!("Invalid JSON request: {e}")))?;
    let object = value.as_object_mut().ok_or_else(|| {
        ProxyError::Transform("Invalid JSON request: body must be a JSON object".to_string())
    })?;
    object.insert("model".to_string(), Value::String(target_model.to_string()));
    Ok(value)
}

/// Headers for a native Anthropic upstream.
///
/// Kept as a thin, testable projection of the provider's `auth` contract: native
/// Messages auth is `x-api-key` (never `Authorization: Bearer`), plus
/// `anthropic-version` and the merged `anthropic-beta`.
fn upstream_headers(
    provider: &dyn UpstreamProvider,
    api_key: Option<&str>,
    client: &ClientHeaders,
) -> Vec<(String, String)> {
    provider
        .auth(&Credentials::new(api_key).with_anthropic_headers(
            client.anthropic_beta.as_deref(),
            client.anthropic_version.as_deref(),
        ))
        .iter()
        .map(|(name, value)| {
            (name.as_str().to_string(), value.to_str().unwrap_or_default().to_string())
        })
        .collect()
}

/// Re-encode one SSE event. Event names are preserved when present, and
/// multi-line data keeps one `data:` field per line (SSE joins them with `\n`
/// on the client side, so the payload survives exactly).
pub(crate) fn encode_event(event: Option<&str>, data: &str) -> String {
    let mut out = String::new();
    if let Some(name) = event {
        out.push_str("event: ");
        out.push_str(name);
        out.push('\n');
    }
    for line in data.split('\n') {
        out.push_str("data: ");
        out.push_str(line);
        out.push('\n');
    }
    out.push('\n');
    out
}

pub(crate) fn keepalive_event() -> Bytes {
    Bytes::from_static(KEEPALIVE_EVENT.as_bytes())
}

fn error_event(error_type: &str, message: &str) -> Bytes {
    let event = json!({
        "type": "error",
        "error": { "type": error_type, "message": message }
    });
    Bytes::from(format!(
        "event: error\ndata: {}\n\n",
        serde_json::to_string(&event).unwrap_or_default()
    ))
}

fn message_stop_event() -> Bytes {
    Bytes::from_static(b"event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n")
}

// ═══════════════════════════════════════════════════════════════════════════════
// Usage aggregation (read-only: usage is never rewritten on the wire)
// ═══════════════════════════════════════════════════════════════════════════════

/// Anthropic token accounting observed while relaying. Mirrors the native split
/// (`input_tokens` excludes cache reads) so metrics match what CC sees.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RelayUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_creation_input_tokens: u32,
    pub cache_read_input_tokens: u32,
    pub web_search_requests: u32,
    pub web_fetch_requests: u32,
}

impl RelayUsage {
    /// Merge a native `usage` object. Values are cumulative upstream, so `max`
    /// both tolerates repeats and never loses a final count to a placeholder 0.
    fn merge(&mut self, usage: &Value) {
        fn count(usage: &Value, key: &str) -> Option<u32> {
            usage.get(key).and_then(Value::as_u64).map(|v| v.min(u32::MAX as u64) as u32)
        }
        if let Some(v) = count(usage, "input_tokens") {
            self.input_tokens = self.input_tokens.max(v);
        }
        if let Some(v) = count(usage, "output_tokens") {
            self.output_tokens = self.output_tokens.max(v);
        }
        if let Some(v) = count(usage, "cache_creation_input_tokens") {
            self.cache_creation_input_tokens = self.cache_creation_input_tokens.max(v);
        }
        if let Some(v) = count(usage, "cache_read_input_tokens") {
            self.cache_read_input_tokens = self.cache_read_input_tokens.max(v);
        }
        if let Some(server) = usage.get("server_tool_use") {
            if let Some(v) = count(server, "web_search_requests") {
                self.web_search_requests = self.web_search_requests.max(v);
            }
            if let Some(v) = count(server, "web_fetch_requests") {
                self.web_fetch_requests = self.web_fetch_requests.max(v);
            }
        }
    }
}

/// Observable state of one relayed stream.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct RelayStats {
    pub events: u64,
    pub message_started: bool,
    pub message_stopped: bool,
    /// The upstream sent an `error` event (or the relay aborted the stream).
    pub failed: bool,
    pub usage: RelayUsage,
}

// ═══════════════════════════════════════════════════════════════════════════════
// SSE relay state machine (pure, no I/O)
// ═══════════════════════════════════════════════════════════════════════════════

/// Relays native Anthropic SSE events, rewriting only the model id.
pub(crate) struct AnthropicRelay {
    original_model: String,
    stats: RelayStats,
}

impl AnthropicRelay {
    pub(crate) fn new(original_model: impl Into<String>) -> Self {
        Self { original_model: original_model.into(), stats: RelayStats::default() }
    }

    pub(crate) fn stats(&self) -> &RelayStats {
        &self.stats
    }

    /// Process one upstream event and return the bytes to send to the client.
    /// Events are never dropped, even when their JSON is malformed.
    pub(crate) fn on_event(&mut self, event: &SseEvent) -> Vec<Bytes> {
        self.stats.events += 1;
        if let Ok(mut value) = serde_json::from_str::<Value>(&event.data) {
            self.observe(&value);
            if let Some(rewritten) = self.rewrite_model(&mut value) {
                return vec![Bytes::from(encode_event(event.event.as_deref(), &rewritten))];
            }
        }
        vec![Bytes::from(encode_event(event.event.as_deref(), &event.data))]
    }

    /// Abort an in-flight relay (timeout, shutdown, transport error, overflow):
    /// emit a native error event and close the message if it was started.
    pub(crate) fn abort(&mut self, error_type: &str, message: &str) -> Vec<Bytes> {
        let mut out = vec![error_event(error_type, message)];
        if self.stats.message_started && !self.stats.message_stopped {
            out.push(message_stop_event());
            self.stats.message_stopped = true;
        }
        self.stats.failed = true;
        out
    }

    /// EOF finalizer. A truncated stream is closed locally (like the NIM path's
    /// COR-04 handling) so Claude Code never hangs waiting for `message_stop`.
    pub(crate) fn finish(&mut self) -> Vec<Bytes> {
        if self.stats.failed {
            return Vec::new();
        }
        if !self.stats.message_started {
            self.stats.failed = true;
            return vec![error_event(
                "api_error",
                "Upstream returned no message_start event; the response is empty.",
            )];
        }
        if !self.stats.message_stopped {
            self.stats.message_stopped = true;
            self.stats.failed = true;
            return vec![
                error_event(
                    "api_error",
                    "Upstream stream ended before message_stop; the response is incomplete.",
                ),
                message_stop_event(),
            ];
        }
        Vec::new()
    }

    fn observe(&mut self, value: &Value) {
        match value.get("type").and_then(Value::as_str) {
            Some("message_start") => {
                self.stats.message_started = true;
                if let Some(usage) = value.get("message").and_then(|m| m.get("usage")) {
                    self.stats.usage.merge(usage);
                }
            }
            Some("message_delta") => {
                if let Some(usage) = value.get("usage") {
                    self.stats.usage.merge(usage);
                }
            }
            Some("message_stop") => self.stats.message_stopped = true,
            Some("error") => self.stats.failed = true,
            _ => {}
        }
    }

    /// Rewrite `message_start.message.model` to the client alias. Returns the
    /// re-encoded JSON only when a rewrite happened; every other event keeps its
    /// original data string.
    fn rewrite_model(&self, value: &mut Value) -> Option<String> {
        if value.get("type").and_then(Value::as_str) != Some("message_start") {
            return None;
        }
        let message = value.get_mut("message")?.as_object_mut()?;
        if !message.contains_key("model") {
            return None;
        }
        message.insert("model".to_string(), Value::String(self.original_model.clone()));
        serde_json::to_string(value).ok()
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Pure non-streaming helpers
// ═══════════════════════════════════════════════════════════════════════════════

/// Restore the client model alias in a non-streaming native response and read
/// its usage. A body that is not a JSON object (or has no `model`) is returned
/// byte-identical.
pub(crate) fn rewrite_non_streaming_body(
    body: &[u8],
    original_model: &str,
) -> (Vec<u8>, RelayUsage) {
    let mut usage = RelayUsage::default();
    let Ok(mut value) = serde_json::from_slice::<Value>(body) else {
        return (body.to_vec(), usage);
    };
    let Some(object) = value.as_object_mut() else {
        return (body.to_vec(), usage);
    };
    if let Some(raw_usage) = object.get("usage") {
        usage.merge(raw_usage);
    }
    if !object.contains_key("model") {
        return (body.to_vec(), usage);
    }
    object.insert("model".to_string(), Value::String(original_model.to_string()));
    (serde_json::to_vec(&value).unwrap_or_else(|_| body.to_vec()), usage)
}

// ═══════════════════════════════════════════════════════════════════════════════
// Headers
// ═══════════════════════════════════════════════════════════════════════════════

/// Native response headers worth relaying back to the client. Everything else
/// (content-length, transfer-encoding, content-encoding, …) describes the
/// upstream hop, not the NEXUS response.
pub(crate) fn is_relayable_header(name: &str) -> bool {
    matches!(name, "request-id" | "x-request-id" | "retry-after")
        || name.starts_with("anthropic-ratelimit-")
}

pub(crate) fn copy_upstream_headers(upstream: &reqwest::header::HeaderMap, out: &mut HeaderMap) {
    for (name, value) in upstream {
        if !is_relayable_header(name.as_str()) {
            continue;
        }
        let (Ok(name), Ok(value)) = (
            axum::http::HeaderName::from_bytes(name.as_str().as_bytes()),
            HeaderValue::from_bytes(value.as_bytes()),
        ) else {
            continue;
        };
        out.insert(name, value);
    }
}

/// Relay a native error response: original status, body and native headers,
/// plus the retry hints CC's SDK reads.
pub(crate) fn relay_error_response(
    status: StatusCode,
    upstream_headers: &reqwest::header::HeaderMap,
    body: String,
) -> Response {
    let retryable = matches!(status.as_u16(), 429 | 500..=504 | 529);
    let mut response = Response::new(Body::from(body));
    *response.status_mut() = status;
    copy_upstream_headers(upstream_headers, response.headers_mut());
    response.headers_mut().insert(
        "x-should-retry",
        if retryable {
            HeaderValue::from_static("true")
        } else {
            HeaderValue::from_static("false")
        },
    );
    if retryable && !response.headers().contains_key("retry-after") {
        response.headers_mut().insert(
            "retry-after",
            if status.as_u16() == 429 {
                HeaderValue::from_static("10")
            } else {
                HeaderValue::from_static("5")
            },
        );
    }
    response
}

// ═══════════════════════════════════════════════════════════════════════════════
// Upstream send + retry
// ═══════════════════════════════════════════════════════════════════════════════

/// Final result of the upstream send loop. Native errors are data, not a
/// `ProxyError`: the caller relays them to the client unchanged.
pub(crate) enum SendOutcome {
    Success(reqwest::Response),
    Failure { status: StatusCode, headers: reqwest::header::HeaderMap, body: String },
}

/// Retry policy for the passthrough path. Only transient classes are retried:
/// a `Fixable` native error is relayed instead of being auto-"fixed", because
/// mutating a native request (e.g. halving `max_tokens`) can break invariants
/// such as `thinking.budget_tokens < max_tokens`.
pub(crate) fn retry_delay(class: &ErrorClass, attempt: u32) -> Option<u64> {
    match class {
        ErrorClass::Retryable { base_delay_ms, max_retries, .. } if attempt < *max_retries => {
            Some(delay_with_jitter(*base_delay_ms, attempt))
        }
        _ => None,
    }
}

async fn sleep_or_shutdown(millis: u64) -> ProxyResult<()> {
    tokio::select! {
        _ = tokio::time::sleep(Duration::from_millis(millis)) => Ok(()),
        _ = crate::SHUTDOWN_TOKEN.cancelled() => Err(ProxyError::Upstream(
            "Server is shutting down — request not retried".to_string(),
        )),
    }
}

/// One send loop for the native dialect: the provider owns URL/auth/classification.
#[allow(clippy::too_many_arguments)] // mirrors the handler's signature style in this crate
async fn send_with_retry(
    client: &Client,
    config: &Config,
    provider: &dyn UpstreamProvider,
    upstream_name: &str,
    upstream_model: &str,
    body: &Value,
    client_headers: &ClientHeaders,
    streaming: bool,
) -> ProxyResult<SendOutcome> {
    let url = provider.endpoint();
    let api_key = config.get_upstream_key(upstream_name);
    let mut attempt: u32 = 0;
    let mut first_byte_stalls: u32 = 0;

    loop {
        attempt += 1;
        if attempt > 1 && crate::IS_DRAINING.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!("Server is draining — skipping retry (attempt {})", attempt);
            return Err(ProxyError::Upstream(
                "Server is shutting down — request not retried".to_string(),
            ));
        }

        let mut builder = client
            .post(&url)
            .header(reqwest::header::CONTENT_TYPE, "application/json")
            .json(body)
            .version(reqwest::Version::HTTP_11);
        if streaming {
            builder = builder.header(reqwest::header::ACCEPT, "text/event-stream");
        }
        for (name, value) in upstream_headers(provider, api_key.as_deref(), client_headers) {
            builder = builder.header(name, value);
        }

        let response = match tokio::time::timeout(
            Duration::from_secs(first_byte_timeout_secs()),
            builder.send(),
        )
        .await
        {
            Ok(Ok(response)) => response,
            Ok(Err(transport_err)) => {
                let kind = if transport_err.is_connect() {
                    "connect"
                } else if transport_err.is_timeout() {
                    "timeout"
                } else {
                    "request"
                };
                tracing::error!(
                    "⛔ [anthropic] transport {} error (model '{}', attempt {}): {}",
                    kind,
                    upstream_model,
                    attempt,
                    transport_err
                );
                // Same bound as the OpenAI path's transport retries.
                if attempt >= 3 {
                    return Err(ProxyError::Upstream(format!(
                        "Transport {kind} error after {attempt} attempts: {transport_err} (upstream '{upstream_name}')"
                    )));
                }
                let delay = delay_with_jitter(1000, attempt);
                sleep_or_shutdown(delay).await?;
                continue;
            }
            Err(_elapsed) => {
                tracing::error!(
                    "⛔ [anthropic] first-byte timeout: upstream '{}' sent no response within {}s",
                    upstream_name,
                    first_byte_timeout_secs()
                );
                if let Some(delay) = first_byte_retry_delay_ms(first_byte_stalls) {
                    first_byte_stalls += 1;
                    sleep_or_shutdown(delay).await?;
                    continue;
                }
                return Err(ProxyError::Upstream(format!(
                    "Upstream '{upstream_name}' stalled: no response within {}s (model unavailable)",
                    first_byte_timeout_secs()
                )));
            }
        };

        let status = response.status();
        if status.is_success() {
            return Ok(SendOutcome::Success(response));
        }

        let headers = response.headers().clone();
        let text = response.text().await.unwrap_or_default();
        let class = provider.classify_error(status.as_u16(), &text);
        crate::telemetry::metrics::record_upstream_error(
            upstream_model,
            upstream_name,
            class.reason(),
        );

        match retry_delay(&class, attempt) {
            Some(delay) => {
                tracing::warn!(
                    "🔄 [anthropic] {} ({}, attempt {}) — retrying in {}ms",
                    status.as_u16(),
                    class.reason(),
                    attempt,
                    delay
                );
                sleep_or_shutdown(delay).await?;
            }
            None => {
                tracing::warn!(
                    "⛔ [anthropic] {} ({}) not retried — relaying the native error",
                    status.as_u16(),
                    class.reason()
                );
                return Ok(SendOutcome::Failure {
                    status: StatusCode::from_u16(status.as_u16())
                        .unwrap_or(StatusCode::BAD_GATEWAY),
                    headers,
                    body: text,
                });
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Streaming relay
// ═══════════════════════════════════════════════════════════════════════════════

/// Wrap the upstream SSE byte stream into a native Anthropic relay.
///
/// Holds the per-model permit for the stream's whole lifetime, emits native
/// `ping` keep-alives on idle gaps, enforces the per-model chunk timeout, honors
/// shutdown, and records stream metrics at the end.
pub(crate) fn create_anthropic_relay_stream(
    stream: impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
    permit: tokio::sync::OwnedSemaphorePermit,
    original_model: String,
    upstream_model: String,
    upstream_name: String,
    shutdown_token: CancellationToken,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    let stream = crate::proxy::streaming::hold_permit_for_stream(stream, permit);
    let start_time = std::time::Instant::now();

    async_stream::stream! {
        let mut parser = SseParser::new(MAX_SSE_BUFFER);
        let mut relay = AnthropicRelay::new(original_model);
        let chunk_timeout = resolve_chunk_timeout(&upstream_model);
        let keepalive_interval = Duration::from_secs(
            crate::proxy::streaming::KEEPALIVE_INTERVAL_SECS.min(chunk_timeout),
        );
        let mut last_keepalive = std::time::Instant::now();
        let mut consecutive_keepalives: u32 = 0;
        let mut aborted = false;

        tokio::pin!(stream);

        loop {
            let chunk = tokio::select! {
                item = tokio::time::timeout(keepalive_interval, stream.next()) => match item {
                    Ok(Some(chunk)) => chunk,
                    Ok(None) => break,
                    Err(_) => {
                        if last_keepalive.elapsed().as_secs() >= crate::proxy::streaming::KEEPALIVE_INTERVAL_SECS {
                            yield Ok(keepalive_event());
                            last_keepalive = std::time::Instant::now();
                            consecutive_keepalives += 1;
                            let max_consecutive =
                                (chunk_timeout / crate::proxy::streaming::KEEPALIVE_INTERVAL_SECS).max(1);
                            if consecutive_keepalives >= max_consecutive as u32 {
                                for b in relay.abort(
                                    "api_error",
                                    &format!(
                                        "Stream timeout: upstream stopped responding after {}s. The response may be incomplete.",
                                        chunk_timeout
                                    ),
                                ) {
                                    yield Ok(b);
                                }
                                aborted = true;
                                break;
                            }
                            continue;
                        }
                        continue;
                    }
                },
                _ = shutdown_token.cancelled() => {
                    for b in relay.abort(
                        "api_error",
                        "Server is shutting down for restart. Please retry — your request will be processed by the new instance.",
                    ) {
                        yield Ok(b);
                    }
                    aborted = true;
                    break;
                }
            };

            last_keepalive = std::time::Instant::now();
            consecutive_keepalives = 0;

            match chunk {
                Ok(bytes) => {
                    if parser.push(&bytes).is_err() {
                        for b in relay.abort(
                            "api_error",
                            "SSE buffer overflow: upstream event exceeded the configured limit.",
                        ) {
                            yield Ok(b);
                        }
                        aborted = true;
                        break;
                    }
                    while let Some(event) = parser.next_event() {
                        for b in relay.on_event(&event) {
                            yield Ok(b);
                        }
                    }
                }
                Err(err) => {
                    for b in relay.abort(
                        "api_error",
                        &format!(
                            "Stream error: {}. This is a transient upstream error — retry should succeed.",
                            err
                        ),
                    ) {
                        yield Ok(b);
                    }
                    aborted = true;
                    break;
                }
            }
        }

        if !aborted {
            if let Some(event) = parser.finish() {
                for b in relay.on_event(&event) {
                    yield Ok(b);
                }
            }
        }
        for b in relay.finish() {
            yield Ok(b);
        }

        let stats = relay.stats();
        crate::telemetry::metrics::record_upstream_tokens(
            &upstream_model,
            stats.usage.input_tokens,
            stats.usage.output_tokens,
        );
        crate::telemetry::metrics::record_upstream_duration(
            &upstream_model,
            &upstream_name,
            start_time.elapsed().as_secs_f64(),
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Handler
// ═══════════════════════════════════════════════════════════════════════════════

/// COR-24 headers for the native path.
///
/// The native path deliberately skips the context pre-check (the upstream owns its
/// limits and returns a native `invalid_request_error`), but the effective values
/// still have to be reported: catalog/fallback resolution needs no probe, and CC's
/// context window is a client-side fact. Provenance is kept honest: an unverified
/// catalog value is reported as unverified, never as measured.
fn insert_capability_headers(
    headers: &mut HeaderMap,
    config: &Config,
    upstream_name: &str,
    target_model: &str,
    client_model: &str,
) {
    let fallback = crate::proxy::discovery::default_context_limit();
    let effective = crate::capabilities::resolve_context(
        crate::config::UpstreamType::Anthropic,
        target_model,
        None,
        fallback,
    );
    let context_limit = effective.operational_context_window(fallback);
    let cc_context_window = super::resolve_cc_context_window(client_model, config);
    let report = crate::capabilities::CapabilityReport::resolve(
        crate::config::UpstreamType::Anthropic,
        upstream_name,
        target_model,
        context_limit,
        cc_context_window,
        effective.context_source,
    );
    crate::telemetry::metrics::record_effective_capabilities(&report);
    report.insert_headers(headers);
}

/// Native `/v1/messages` passthrough for Anthropic upstreams.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_anthropic_passthrough(
    config: Arc<Config>,
    client: Client,
    raw_body: &[u8],
    original_req: &anthropic::AnthropicRequest,
    target_model: &str,
    upstream_name: &str,
    model_semaphores: ModelSemaphores,
    client_headers: ClientHeaders,
) -> ProxyResult<Response> {
    let streaming = original_req.stream.unwrap_or(false);
    let body = prepare_request_body(raw_body, target_model)?;

    // The Anthropic dialect is owned by the provider (endpoint, auth, classification);
    // the handler only executes it. Built from the reloaded config snapshot, so a base
    // URL/key change is picked up by the next request without a restart (COR-16).
    let base_url = config
        .upstreams
        .get(upstream_name)
        .or_else(|| config.upstreams.get("default"))
        .map(|upstream| upstream.base_url.clone())
        .unwrap_or_else(|| config.base_url.clone());
    let provider = build_provider(
        upstream_name,
        &base_url,
        config.get_upstream_type(upstream_name),
        client.clone(),
    );

    let acquire_result = acquire_model_permit(
        &model_semaphores,
        target_model,
        config.max_concurrent_per_model,
        config.permit_timeout_secs,
        config.max_queue_depth,
    )
    .await?;
    let permit = acquire_result.permit;
    let available_permits = acquire_result.available_permits;
    let queue_depth = acquire_result.queue_depth;

    tracing::info!(
        "🔌 Native Anthropic passthrough: upstream='{}' model='{}' streaming={}",
        upstream_name,
        target_model,
        streaming
    );

    let request_start = std::time::Instant::now();
    let outcome = send_with_retry(
        &client,
        &config,
        provider.as_ref(),
        upstream_name,
        target_model,
        &body,
        &client_headers,
        streaming,
    )
    .await?;
    let original_model = original_req.model.clone();

    match outcome {
        SendOutcome::Failure { status, headers, body } => {
            crate::telemetry::metrics::record_upstream_duration(
                target_model,
                upstream_name,
                request_start.elapsed().as_secs_f64(),
            );
            Ok(relay_error_response(status, &headers, body))
        }
        SendOutcome::Success(response) => {
            let upstream_headers = response.headers().clone();
            if streaming {
                let relay_stream = create_anthropic_relay_stream(
                    response.bytes_stream(),
                    permit,
                    original_model,
                    target_model.to_string(),
                    upstream_name.to_string(),
                    crate::SHUTDOWN_TOKEN.clone(),
                );

                let mut headers = HeaderMap::new();
                headers.insert("Content-Type", HeaderValue::from_static("text/event-stream"));
                headers.insert("Cache-Control", HeaderValue::from_static("no-cache"));
                headers.insert("Connection", HeaderValue::from_static("keep-alive"));
                // Single target on this path: 0 skipped targets is the truth. The
                // multi-target executor that can report more does not exist yet.
                AttemptHeaders::new(TargetKey::new(upstream_name, target_model))
                    .insert(&mut headers);
                copy_upstream_headers(&upstream_headers, &mut headers);
                insert_ratelimit_headers(&mut headers, available_permits, queue_depth);
                insert_capability_headers(
                    &mut headers,
                    &config,
                    upstream_name,
                    target_model,
                    &original_req.model,
                );
                crate::telemetry::metrics::record_upstream_request(
                    target_model,
                    upstream_name,
                    true,
                );
                Ok((headers, Body::from_stream(relay_stream)).into_response())
            } else {
                let status = response.status();
                let bytes = response.bytes().await?;
                let (rewritten, usage) = rewrite_non_streaming_body(&bytes, &original_model);

                let mut response = Response::new(Body::from(rewritten));
                *response.status_mut() = status;
                response
                    .headers_mut()
                    .insert("Content-Type", HeaderValue::from_static("application/json"));
                AttemptHeaders::new(TargetKey::new(upstream_name, target_model))
                    .insert(response.headers_mut());
                copy_upstream_headers(&upstream_headers, response.headers_mut());
                insert_ratelimit_headers(response.headers_mut(), available_permits, queue_depth);
                insert_capability_headers(
                    response.headers_mut(),
                    &config,
                    upstream_name,
                    target_model,
                    &original_req.model,
                );
                crate::telemetry::metrics::record_upstream_request(
                    target_model,
                    upstream_name,
                    false,
                );
                crate::telemetry::metrics::record_upstream_tokens(
                    target_model,
                    usage.input_tokens,
                    usage.output_tokens,
                );
                crate::telemetry::metrics::record_upstream_duration(
                    target_model,
                    upstream_name,
                    request_start.elapsed().as_secs_f64(),
                );
                Ok(response)
            }
        }
    }
}

#[cfg(test)]
#[path = "anthropic_passthrough_test.rs"]
mod anthropic_passthrough_test;
