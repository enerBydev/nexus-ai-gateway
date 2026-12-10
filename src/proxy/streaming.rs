use std::sync::Arc;
use std::time::Duration;

use axum::{
    body::Body,
    http::{HeaderMap, HeaderValue},
    response::{IntoResponse, Response},
};
use bytes::Bytes;
use futures::stream::{Stream, StreamExt};
use reqwest::Client;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::config::Config;
use crate::error::ProxyResult;
use crate::models::{anthropic, openai};
use crate::proxy::concurrency::{acquire_model_permit, insert_ratelimit_headers, ModelSemaphores};
use crate::proxy::retry::{resilient_send_raw, resolve_chunk_timeout, MAX_SSE_BUFFER};
use crate::proxy::token_scaling::scale_token_usage;
use crate::reasoning::transducer::ReasoningTransducer;
use crate::tokenizer;
use crate::web_fetch;

/// COR-15: close the current thinking block's reasoning sub-stream. Any buffered tail
/// (an incomplete `<…` candidate at the block boundary) is emitted as a final
/// `thinking_delta`, then the block's signature_delta is produced from the accumulated
/// thinking and the accumulator is cleared. The transducer keeps its state across
/// blocks: the whole reasoning stream is one logical input, exactly like the batch path.
fn close_reasoning_block(
    transducer: &mut ReasoningTransducer,
    accumulated: &mut String,
    index: i32,
) -> Vec<Bytes> {
    let mut out = Vec::new();
    let tail = transducer.flush();
    if !tail.is_empty() {
        accumulated.push_str(&tail);
        let ev = json!({
            "type": "content_block_delta",
            "index": index,
            "delta": { "type": "thinking_delta", "thinking": tail }
        });
        out.push(Bytes::from(format!(
            "event: content_block_delta\ndata: {}\n\n",
            serde_json::to_string(&ev).unwrap_or_default()
        )));
    }
    if let Some(b) = signature_delta_sse(accumulated, index) {
        out.push(b);
    }
    accumulated.clear();
    out
}

/// Interval for anthropic.keep-alive SSE events (prevents CC timeout on slow upstreams)
pub(crate) const KEEPALIVE_INTERVAL_SECS: u64 = 30;

/// Build the `signature_delta` SSE event for a completed NEXUS thinking block, per the
/// configured signature mode. Returns `None` when no signature should be emitted (mode
/// `omit`/`durable`, or empty thinking). Issue #90-B (ARB L3/L4): completes the thinking
/// sub-protocol that NEXUS previously skipped (it emitted `signature:""` and never a
/// `signature_delta`).
fn signature_delta_sse(thinking: &str, index: i32) -> Option<Bytes> {
    let sig = crate::reasoning::signature::reasoning_signature(thinking)?;
    let ev = json!({
        "type": "content_block_delta",
        "index": index,
        "delta": { "type": "signature_delta", "signature": sig }
    });
    Some(Bytes::from(format!(
        "event: content_block_delta\ndata: {}\n\n",
        serde_json::to_string(&ev).unwrap_or_default()
    )))
}

/// web_fetch server-tool emulation: emit the interception result as the `server_tool_use`
/// and `web_fetch_tool_result` block pair Claude Code expects for its `web_fetch` server
/// tool. A plain text block is NOT recognised by CC ("the model's tool call could not be
/// parsed"). Emits two content blocks at `idx` and `idx+1`; the caller closes any open block
/// first and advances `content_index` by 2.
fn web_fetch_result_sse(tool_id: &str, url: &str, content: &str, idx: i32) -> Vec<Bytes> {
    fn sse(event: &str, v: &serde_json::Value) -> Bytes {
        Bytes::from(format!(
            "event: {event}\ndata: {}\n\n",
            serde_json::to_string(v).unwrap_or_default()
        ))
    }
    let (su, res) = (idx, idx + 1);
    vec![
        sse(
            "content_block_start",
            &json!({"type":"content_block_start","index":su,"content_block":{"type":"server_tool_use","id":tool_id,"name":"web_fetch"}}),
        ),
        sse(
            "content_block_delta",
            &json!({"type":"content_block_delta","index":su,"delta":{"type":"input_json_delta","partial_json":json!({"url":url}).to_string()}}),
        ),
        sse("content_block_stop", &json!({"type":"content_block_stop","index":su})),
        sse(
            "content_block_start",
            &json!({"type":"content_block_start","index":res,"content_block":{"type":"web_fetch_tool_result","tool_use_id":tool_id,"content":{"type":"web_fetch_result","url":url,"content":{"type":"document","source":{"type":"text","media_type":"text/plain","data":content}}}}}),
        ),
        sse("content_block_stop", &json!({"type":"content_block_stop","index":res})),
    ]
}

/// Issue #106: should the silent-turn-death guard fire? True when a turn was started
/// (message_start sent) but no usable content — neither text nor a tool_use — ever reached
/// the client, so the stream would otherwise close content-empty and the CC turn would die
/// silently (the reasoning-only / finish_reason=length case under forced thinking).
fn needs_empty_content_guard(
    message_started: bool,
    content_emitted: bool,
    tool_calls_emitted: bool,
) -> bool {
    message_started && !content_emitted && !tool_calls_emitted
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_streaming(
    config: Arc<Config>,
    client: Client,
    openai_req: openai::OpenAIRequest,
    upstream_name: &str,
    original_model: &str,
    model_semaphores: ModelSemaphores,
    calibration: tokenizer::CalibrationFactors,
    precomputed_estimate: u32,
    context_limit: u32,
    cc_context_window: u32, // Issue #28: resolved dynamically
    _circuit_breaker: &crate::proxy::concurrency::CircuitBreaker,
    shutdown_token: CancellationToken,
    client_headers: crate::proxy::headers::ClientHeaders,
    // COR-24: effective capability values (context/output/price provenance) for headers.
    capability_report: crate::capabilities::CapabilityReport,
) -> ProxyResult<Response> {
    let acquire_result = acquire_model_permit(
        &model_semaphores,
        &openai_req.model,
        config.max_concurrent_per_model,
        config.permit_timeout_secs,
        config.max_queue_depth,
    )
    .await?;
    let permit = acquire_result.permit;

    let url = config.get_upstream_url(upstream_name);
    tracing::debug!("Sending streaming request to {} (upstream: {})", url, upstream_name);
    tracing::debug!("Request model: {}", openai_req.model);

    let mut mutable_req = openai_req;
    let raw_estimate = precomputed_estimate;
    let nim_model_name = mutable_req.model.clone();
    let calibrated_estimate = calibration.apply(&nim_model_name, raw_estimate);
    tracing::debug!(
        "🎯 Token estimate: raw={}, calibrated={} (factor={:.4}, model={})",
        raw_estimate,
        calibrated_estimate,
        calibration.get(&nim_model_name),
        nim_model_name
    );

    let (response, cb_generation, fallback_count) = resilient_send_raw(
        &client,
        &config,
        &mut mutable_req,
        upstream_name,
        _circuit_breaker,
        &client_headers,
    )
    .await?;
    // COR-20: the model that actually served (fallback may have swapped it) owns the
    // breaker outcome, recorded when the stream completes rather than on headers.
    let cb_model = mutable_req.model.clone();

    let effective_effort = mutable_req.reasoning_effort.clone();
    let stream = response.bytes_stream();
    let original_model_owned = original_model.to_string();
    let sse_stream = create_sse_stream(
        stream,
        original_model_owned,
        permit,
        calibrated_estimate,
        raw_estimate,
        // Issue #75/#76: create_sse_stream needs its own owned copy (nim_model_name is used
        // below for the response header + request metric, after this call).
        nim_model_name.clone(),
        upstream_name.to_string(),
        calibration,
        context_limit,
        cc_context_window, // Issue #28: resolved dynamically
        _circuit_breaker,
        cb_model.clone(),
        cb_generation,
        shutdown_token,
        config.clone(),
    );

    let mut headers = HeaderMap::new();
    headers.insert("Content-Type", HeaderValue::from_static("text/event-stream"));
    headers.insert("Cache-Control", HeaderValue::from_static("no-cache"));
    headers.insert("Connection", HeaderValue::from_static("keep-alive"));
    // Issue #75 / COR-07: the router's attempt headers report the target that really
    // served the request (post-fallback), the skipped-model count and the effort sent.
    // CC still sees the original Claude alias in the body (model identity preserved).
    crate::provider::router::AttemptHeaders {
        target: crate::provider::TargetKey::new(upstream_name, cb_model.clone()),
        fallback_count: fallback_count as u32,
        effort_effective: effective_effort.clone(),
    }
    .insert(&mut headers);
    // COR-24: effective context/output values and whether they are verified.
    capability_report.insert_headers(&mut headers);
    // Issue #76: per-upstream-model request metric.
    crate::telemetry::metrics::record_upstream_request(&nim_model_name, upstream_name, true);
    // Issue #59: backpressure headers on successful responses too, so CC can
    // self-throttle before actually hitting the concurrency limit.
    insert_ratelimit_headers(
        &mut headers,
        acquire_result.available_permits,
        acquire_result.queue_depth,
    );

    Ok((headers, Body::from_stream(sse_stream)).into_response())
}

/// COR-20: charge the per-model circuit breaker with the STREAM's outcome. Success is
/// recorded only when the stream terminates without a failure, so a body that breaks
/// mid-stream is not counted as a healthy upstream. The breaker ignores stale
/// generations on its own.
async fn record_stream_breaker_outcome(
    circuit_breaker: &crate::proxy::concurrency::CircuitBreaker,
    model: &str,
    generation: u32,
    failed: bool,
) {
    let cb = circuit_breaker.get(model).await;
    if failed {
        cb.record_failure(generation).await;
    } else {
        cb.record_success(generation).await;
    }
}

/// COR-20: keep a per-model permit alive exactly as long as the wrapped stream.
/// Extracted so the lifetime invariant is testable without a full request: the permit
/// is released when the stream ends, errors, or is dropped by the client — never early.
/// COR-07 reuses it for the native Anthropic relay so both stream paths share one
/// permit-lifetime implementation.
pub(crate) fn hold_permit_for_stream<S>(
    stream: S,
    permit: tokio::sync::OwnedSemaphorePermit,
) -> impl Stream<Item = S::Item> + Send
where
    S: Stream + Send + 'static,
    S::Item: Send,
{
    async_stream::stream! {
        let _permit = permit;
        tokio::pin!(stream);
        while let Some(item) = stream.next().await {
            yield item;
        }
    }
}

#[allow(clippy::too_many_arguments)]
#[allow(unused_assignments)]
pub(crate) fn create_sse_stream(
    stream: impl Stream<Item = Result<Bytes, reqwest::Error>> + Send + 'static,
    original_model: String,
    _permit: tokio::sync::OwnedSemaphorePermit,
    estimated_input_tokens: u32,
    raw_tiktoken_estimate: u32,
    nim_model_name: String,
    // Issue #76: upstream name label for per-upstream-model duration/token metrics.
    upstream_name: String,
    calibration: tokenizer::CalibrationFactors,
    context_limit: u32,
    cc_context_window: u32, // Issue #28: resolved dynamically
    _circuit_breaker: &crate::proxy::concurrency::CircuitBreaker,
    // COR-20: the model that served this stream and the generation it was admitted
    // under; the breaker outcome is recorded when the stream terminates.
    cb_model: String,
    cb_generation: u32,
    shutdown_token: CancellationToken,
    // Issue #64/#65 (Solution A): config for the streaming WebFetch interceptor, which
    // delegates to web_fetch::execute_fetch() (validated, UTF-8-safe, pinned client).
    config: Arc<Config>,
) -> impl Stream<Item = Result<Bytes, std::io::Error>> + Send {
    // COR-20: own the registry handle so the stream does not borrow the caller's
    // reference (the SSE generator outlives the request future that created it).
    let circuit_breaker = _circuit_breaker.clone();
    // COR-20: tie the per-model permit to the upstream stream's lifetime instead of
    // releasing it as soon as tokens flow (which defeated the concurrency cap).
    let stream = hold_permit_for_stream(stream, _permit);
    // Issue #76: stream-lifetime timer for nexus_upstream_duration_seconds (stream start to
    // message_stop).
    let start_time = std::time::Instant::now();
    async_stream::stream! {
        tracing::debug!(
            "[CALIB] Auto-compact scaling: cc_context_window={}K, model_context={}K",
            cc_context_window / 1000,
            context_limit / 1000
        );
        let cc_ctx = cc_context_window;
        let upstream_ctx = context_limit;

        let mut sse = crate::proxy::sse::SseParser::new(MAX_SSE_BUFFER);
        let mut finalized = false;
        // COR-20: did this stream break (error / timeout / overflow)? Drives the
        // circuit-breaker outcome recorded at the end.
        let mut stream_failed = false;
        let mut message_id = None;
        let mut current_model = None;
        let mut content_index = 0;
        let mut tool_call_id = None;
        let mut _tool_call_name: Option<String> = None;
        let mut tool_call_args = String::new();
        let mut has_sent_message_start = false;
        let mut current_block_type: Option<String> = None;
        let original_model_owned = original_model;
        let mut tool_calls_emitted = false;
        // Issue #106: did we forward any *usable* content (text) to CC? A reasoning-only
        // completion (forced thinking on a large context spends the whole budget on
        // reasoning_content -> finish_reason=length, 0 content) would otherwise produce a
        // content-empty stream that kills the CC turn silently.
        let mut content_emitted = false;
        // B3: count intercepted web_fetch calls so the terminal message_delta can report
        // `usage.server_tool_use.web_fetch_requests` (CC tracks server-tool usage there).
        let mut web_fetch_requests: u32 = 0;
        let mut is_intercepting_fetch = false;
        let mut _fetch_tool_name: Option<String> = None;
        let mut _fetch_tool_id_buf: Option<String> = None;
        let mut fetch_args_buffer = String::new();
        let mut accumulated_input_tokens: u32 = estimated_input_tokens;
        let mut accumulated_output_tokens: u32 = 0;
        let mut accumulated_cached_tokens: u32 = 0; // Issue #40: track upstream cache tokens
        let mut saved_stop_reason: Option<String> = None;
        let mut reasoning_poisoned = false;
        // COR-07: a refusal is a turn outcome, not ordinary text: it must reach the
        // terminal message_delta as `stop_reason=refusal`.
        let mut saw_refusal = false;
        // COR-07: choices beyond the first are discarded (Anthropic Messages has one
        // content stream); record it once instead of silently ignoring them.
        let mut recorded_extra_choices = false;
        // Issue #90-B (ARB L4): accumulate the emitted thinking so a `signature_delta`
        // (provenance token) can be emitted before the thinking block closes.
        let mut accumulated_thinking = String::new();
        // COR-15: the reasoning stream is normalized by the same FST the batch path uses,
        // so markers split across deltas (`<previous_rea` + `soning>`) are recognized.
        // State persists across thinking blocks: one logical reasoning stream per turn.
        let mut reasoning_transducer = ReasoningTransducer::new();

        tokio::pin!(stream);

    let mut last_keepalive = std::time::Instant::now();
    // Use min of KEEPALIVE_INTERVAL and CHUNK_TIMEOUT for the select timeout
    // This allows us to emit keep-alive even when CHUNK_TIMEOUT is 120s.
    // Issue #79: thinking models (glm-5, deepseek-r1, qwq) go silent for long stretches
    // during reasoning, so they get a longer per-model chunk timeout.
    let chunk_timeout = resolve_chunk_timeout(&nim_model_name);
    let keepalive_check_interval = Duration::from_secs(KEEPALIVE_INTERVAL_SECS.min(chunk_timeout));
    let mut consecutive_keepalives: u32 = 0;

    loop {
        let chunk = tokio::select! {
            chunk = tokio::time::timeout(keepalive_check_interval, stream.next()) => {
                match chunk {
                    Ok(Some(c)) => {
                        consecutive_keepalives = 0;
                        c
                    }
                    Ok(None) => break,
                    Err(_) => {
                        // Timeout — check if we need keep-alive or if it's a real timeout
                        if last_keepalive.elapsed().as_secs() >= KEEPALIVE_INTERVAL_SECS {
                            // Emit keep-alive event to prevent CC timeout
                            tracing::trace!("📡 Sending anthropic.keep-alive SSE event");
                            yield Ok(Bytes::from("event: anthropic.keep-alive\ndata: {}\n\n"));
                            last_keepalive = std::time::Instant::now();
                            consecutive_keepalives += 1;
                            // If too many consecutive keepalives, the upstream is truly dead
                            let max_consecutive = (chunk_timeout / KEEPALIVE_INTERVAL_SECS).max(1);
                            if consecutive_keepalives >= max_consecutive as u32 {
                                tracing::error!("⏰ Stream chunk timeout after {}s — emitting error event", chunk_timeout);
                                // CR7: Emit error event unconditionally — client needs it even before message_start
                                let error_event = json!({
                                    "type": "error",
                                    "error": {
                                        "type": "api_error",
                                        "message": format!(
                                            "Stream timeout: upstream stopped responding after {}s. The response may be incomplete.",
                                            chunk_timeout
                                        )
                                    }
                                });
                                yield Ok(Bytes::from(format!("event: error\ndata: {}\n\n", serde_json::to_string(&error_event).unwrap_or_default())));
                                    if has_sent_message_start {
                                        // Close any open content blocks
                                        if current_block_type.is_some() {
                                            let stop_block = json!({"type": "content_block_stop", "index": content_index});
                                            yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&stop_block).unwrap_or_default())));
                                        }
                                        // Emit message_stop to cleanly terminate the stream
                                        let stop_event = json!({"type": "message_stop"});
                                        yield Ok(Bytes::from(format!("event: message_stop\ndata: {}\n\n", serde_json::to_string(&stop_event).unwrap_or_default())));
                                    }
                                    stream_failed = true;
                                    finalized = true;
                                    break;
                            }
                            continue; // ← Keep listening, don't break
                        }
                        // Short timeout but not enough for keep-alive — continue listening
                        continue;
                    }
                }
            }
            _ = shutdown_token.cancelled() => {
                // Shutdown signal — emit graceful error event before closing
                tracing::info!("🛑 SSE stream: shutdown signal received — emitting graceful error");
                // CR7: Emit error event unconditionally — client needs it even before message_start
                let error_event = json!({
                    "type": "error",
                    "error": {
                        "type": "api_error",
                        "message": "Server is shutting down for restart. Please retry — your request will be processed by the new instance."
                    }
                });
                yield Ok(Bytes::from(format!("event: error\ndata: {}\n\n", serde_json::to_string(&error_event).unwrap_or_default())));
                if has_sent_message_start {
                    // Close any open content block
                    if current_block_type.is_some() {
                        let stop_block = json!({"type": "content_block_stop", "index": content_index});
                        yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&stop_block).unwrap_or_default())));
                    }
                    // Emit message_stop for clean stream termination
                    let stop_event = json!({"type": "message_stop"});
                    yield Ok(Bytes::from(format!("event: message_stop\ndata: {}\n\n", serde_json::to_string(&stop_event).unwrap_or_default())));
                }
                finalized = true;
                break;
            }
        };

        // Reset keepalive timer when we receive a real chunk
        last_keepalive = std::time::Instant::now();
        consecutive_keepalives = 0;

            match chunk {
                Ok(bytes) => {
                    if let Err(err) = sse.push(&bytes) {
                        let limit = match err {
                            crate::proxy::sse::SseError::BufferOverflow { limit } => limit,
                        };
                        tracing::error!("⛔ SSE buffer overflow: limit {} bytes exceeded — aborting stream", limit);
                        let error_event = json!({
                            "type": "error",
                            "error": {
                                "type": "api_error",
                                "message": "SSE buffer overflow: upstream event exceeded the configured limit."
                            }
                        });
                        yield Ok(Bytes::from(format!("event: error\ndata: {}\n\n",
                            serde_json::to_string(&error_event).unwrap_or_default())));
                        if has_sent_message_start {
                            if current_block_type.is_some() {
                                let stop_block = json!({"type": "content_block_stop", "index": content_index});
                                yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n",
                                    serde_json::to_string(&stop_block).unwrap_or_default())));
                            }
                            let stop_event = json!({"type": "message_stop"});
                            yield Ok(Bytes::from(format!("event: message_stop\ndata: {}\n\n",
                                serde_json::to_string(&stop_event).unwrap_or_default())));
                        }
                        stream_failed = true;
                        finalized = true;
                        break;
                    }

                    while let Some(event) = sse.next_event() {
                        let line = event.to_legacy_block();

                        if line.trim().is_empty() {
                            continue;
                        }

                        for l in line.lines() {
                            if let Some(data) = l.strip_prefix("data: ") {
                                if data.trim() == "[DONE]" {
                                    // Issue #64/#65/A1: flush a pending WebFetch interception. With NIM the
                                    // finish_reason branch is not reliably reached after a web_fetch tool_call,
                                    // so without this the interception is abandoned and the model gets nothing
                                    // (A1). Execute it here via execute_fetch (validated + UTF-8-safe) and emit
                                    // the content as a self-contained text block. The is_intercepting_fetch
                                    // guard makes this idempotent with the finish_reason path.
                                    if is_intercepting_fetch {
                                        let fetch_url = web_fetch::extract_url_from_raw(&fetch_args_buffer).unwrap_or_default();
                                        let fetch_result = if fetch_url.is_empty() || !fetch_url.starts_with("http") {
                                            "Error: Could not extract valid URL".to_string()
                                        } else {
                                            tracing::info!("[WebFetch/Stream] Executing fetch for: {} (flushed at [DONE])", fetch_url);
                                            web_fetch::execute_fetch(&fetch_url, &config)
                                                .await
                                                .unwrap_or_else(|e| format!("Error fetching {}: {}", fetch_url, e))
                                        };
                                        tracing::info!("[WebFetch/Stream] Fetched {} bytes (flushed at [DONE])", fetch_result.len());
                                        if current_block_type.is_some() {
                                            let ev = json!({"type": "content_block_stop", "index": content_index});
                                            yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&ev).unwrap_or_default())));
                                            content_index += 1;
                                        }
                                        let srv_id = format!("srvtoolu_nexus{}", content_index);
                                        for b in web_fetch_result_sse(&srv_id, &fetch_url, &fetch_result, content_index) {
                                            yield Ok(b);
                                        }
                                        content_index += 2;
                                        current_block_type = None;
                                        content_emitted = true; // B3: fetch result is server-tool content
                                        web_fetch_requests += 1;
                                        is_intercepting_fetch = false;
                                        // CodeRabbit: when the finish_reason branch never ran (the common NIM
                                        // web_fetch case), saved_stop_reason is None and the terminal
                                        // message_delta (stop_reason + scaled usage) below would be skipped.
                                        // Set it so the stream ends with a proper message_delta, matching the
                                        // non-streaming contract.
                                        if saved_stop_reason.is_none() {
                                            saved_stop_reason = Some("end_turn".to_string());
                                        }
                                    }
                                    // Issue #106: silent turn death guard. If a turn was started (message_start
                                    // sent) but ZERO usable content reached CC — only reasoning_content, which
                                    // happens when forced thinking on a large context spends the whole output
                                    // budget reasoning (finish_reason=length) — inject a synthetic text block so
                                    // CC receives a visible, explained turn instead of a content-empty stream
                                    // that dies silently. tool_calls_emitted covers valid tool_use turns.
                                    if needs_empty_content_guard(has_sent_message_start, content_emitted, tool_calls_emitted) {
                                        if current_block_type.is_some() {
                                            let ev = json!({"type": "content_block_stop", "index": content_index});
                                            yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&ev).unwrap_or_default())));
                                            content_index += 1;
                                            current_block_type = None;
                                        }
                                        let notice = "[NEXUS] The model returned no answer: it spent its entire output budget on internal reasoning for this large context and produced no content (finish_reason=length). Try /compact to shrink the context, or retry — the request may be too large for thinking mode.";
                                        let ev = json!({"type": "content_block_start", "index": content_index, "content_block": {"type": "text", "text": ""}});
                                        yield Ok(Bytes::from(format!("event: content_block_start\ndata: {}\n\n", serde_json::to_string(&ev).unwrap_or_default())));
                                        let ev = json!({"type": "content_block_delta", "index": content_index, "delta": {"type": "text_delta", "text": notice}});
                                        yield Ok(Bytes::from(format!("event: content_block_delta\ndata: {}\n\n", serde_json::to_string(&ev).unwrap_or_default())));
                                        let ev = json!({"type": "content_block_stop", "index": content_index});
                                        yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&ev).unwrap_or_default())));
                                        content_index += 1;
                                        content_emitted = true;
                                        // Close the turn cleanly so CC shows the notice instead of treating a
                                        // bare finish_reason=length (max_tokens) as a truncation to continue.
                                        saved_stop_reason = Some("end_turn".to_string());
                                        tracing::warn!("[STREAM] Issue #106 guard: upstream emitted 0 content tokens (reasoning-only) - injected fallback to prevent silent turn death");
                                    }
                                    // B3 (PRIMARY FIX): a web_fetch interception is a COMPLETED server-tool
                                    // turn — NEXUS executed the fetch inline and emitted server_tool_use +
                                    // web_fetch_tool_result. It is NOT a pending client tool call. CC rejects
                                    // a turn whose stop_reason is "tool_use" but which carries zero client
                                    // `tool_use` blocks (server_tool_use is excluded) with "the model's tool
                                    // call could not be parsed". map_stop_reason() returns "tool_use" whenever
                                    // the model emitted any tool_call, so override to end_turn here.
                                    // (Reverse-engineered from the CC 2.1.175 binary, offset 241314738.)
                                    if web_fetch_requests > 0 {
                                        saved_stop_reason = Some("end_turn".to_string());
                                    }
                                    let stop = saved_stop_reason.clone().unwrap_or_else(|| "end_turn".to_string());
                                    {
                                        // Issue #40: split input into non-cached + cached portions.
                                        // Clamp cached to total (defensive against malformed upstream).
                                        let cached_input = accumulated_cached_tokens.min(accumulated_input_tokens);
                                        let non_cached_input = accumulated_input_tokens - cached_input;
                                        let scaled_delta = scale_token_usage(non_cached_input, accumulated_output_tokens, upstream_ctx, cc_ctx, "streaming-delta");
                                        let scaled_cache = if cached_input > 0 {
                                            scale_token_usage(cached_input, 0, upstream_ctx, cc_ctx, "streaming-cache").input
                                        } else {
                                            0
                                        };
                                        let mut usage = json!({
                                            "input_tokens": scaled_delta.input,
                                            "output_tokens": scaled_delta.output,
                                            "cache_creation_input_tokens": 0,
                                            "cache_read_input_tokens": scaled_cache
                                        });
                                        // B3: report server-tool usage so CC recognises the web_fetch result.
                                        if web_fetch_requests > 0 {
                                            usage["server_tool_use"] = json!({"web_fetch_requests": web_fetch_requests});
                                        }
                                        let delta_event = json!({
                                            "type": "message_delta",
                                            "delta": {
                                                "stop_reason": stop,
                                                "stop_sequence": serde_json::Value::Null,
                                            },
                                            "usage": usage
                                        });
                                        let sse_data = format!("event: message_delta\ndata: {}\n\n",
                                            serde_json::to_string(&delta_event).unwrap_or_default());
                                        yield Ok(Bytes::from(sse_data));
                                        tracing::info!("📊 Token usage: input={}, output={}", accumulated_input_tokens, accumulated_output_tokens);
                                    }
                                    let event = json!({"type": "message_stop"});
                                    let sse_data = format!("event: message_stop\ndata: {}\n\n",
                                        serde_json::to_string(&event).unwrap_or_default());
                                    yield Ok(Bytes::from(sse_data));
                                    finalized = true;
                                    continue;
                                }

                                let parsed_chunk = serde_json::from_str::<openai::StreamChunk>(data);
                                if parsed_chunk.is_err() {
                                    metrics::counter!(
                                        "nexus_sse_dropped_events_total",
                                        "reason" => "invalid_json"
                                    )
                                    .increment(1);
                                    tracing::warn!(
                                        "SSE event dropped: invalid JSON ({} bytes)",
                                        data.len()
                                    );
                                }
                                if let Ok(chunk) = parsed_chunk {
                                    if message_id.is_none() {
                                        message_id = Some(chunk.id.clone());
                                    }
                                    if current_model.is_none() {
                                        current_model = Some(chunk.model.clone());
                                        tracing::info!("🤖 NIM model: {} (CC alias: {})", chunk.model, original_model_owned);
                                    }

                                    if chunk.choices.len() > 1 && !recorded_extra_choices {
                                        recorded_extra_choices = true;
                                        crate::adapters::record_losses(
                                            crate::adapters::Dialect::ChatCompletions,
                                            &[crate::adapters::AdapterLoss::ExtraChoices {
                                                dropped: chunk.choices.len() - 1,
                                            }],
                                        );
                                    }

                                    if let Some(usage) = &chunk.usage {
                                        // COR-26: upstream usage is authoritative when it
                                        // reports a real prompt count; it also feeds the
                                        // per-model calibration. A missing or zero block
                                        // must never clobber the precheck estimate.
                                        if let Some(real_prompt) = tokenizer::observe_upstream_usage(
                                            &calibration,
                                            &nim_model_name,
                                            raw_tiktoken_estimate,
                                            Some(usage),
                                        ) {
                                            accumulated_input_tokens = real_prompt;
                                            accumulated_output_tokens = usage.completion_tokens;
                                            // Issue #40: capture cached tokens when upstream reports them
                                            accumulated_cached_tokens = usage.prompt_tokens_details
                                                .as_ref()
                                                .map(|d| d.cached_tokens)
                                                .unwrap_or(0);

                                            // FIX 2: Check if context is nearly full AFTER successful retry.
                                            // When Fixable retry succeeds (reducing max_tokens), the request
                                            // completes but context keeps growing. If scaled tokens exceed the
                                            // configurable threshold (default 90%) of CC's context window, emit
                                            // an error event so CC shows "Use /compact".
                                            // Only .input needed; output=0 because input/output scaling are independent
                                            let scaled_for_check = scale_token_usage(real_prompt, 0, upstream_ctx, cc_ctx, "streaming-overflow").input;
                                            let context_threshold_pct = crate::proxy::get_overflow_threshold_pct();
                                            let context_threshold = cc_context_window * context_threshold_pct / 100;
                                            if scaled_for_check > context_threshold {
                                                tracing::warn!(
                                                    "[WARN] Context nearly full ({} scaled tokens = {}% of {}K, threshold={}%) — emitting error to trigger /compact",
                                                    scaled_for_check,
                                                    scaled_for_check * 100 / cc_context_window,
                                                    cc_context_window / 1000,
                                                    context_threshold_pct
                                                );
                                                // Close any open content block before emitting error
                                                if current_block_type.is_some() {
                                                    let stop_block = json!({"type": "content_block_stop", "index": content_index});
                                                    yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n", serde_json::to_string(&stop_block).unwrap_or_default())));
                                                }
                                                // Emit error event with invalid_request_error type
                                                // CC treats this as non-retryable and shows "Use /compact" to user
                                                let error_event = json!({
                                                    "type": "error",
                                                    "error": {
                                                        "type": "invalid_request_error",
                                                        "message": format!(
                                                            "Context window {}% full ({}/{}K, threshold={}%). Use /compact to reduce context.",
                                                            scaled_for_check * 100 / cc_context_window,
                                                            scaled_for_check / 1000,
                                                            cc_context_window / 1000,
                                                            context_threshold_pct
                                                        )
                                                    }
                                                });
                                                yield Ok(Bytes::from(format!("event: error\ndata: {}\n\n", serde_json::to_string(&error_event).unwrap_or_default())));
                                                // Clean stream termination
                                                let stop_event = json!({"type": "message_stop"});
                                                yield Ok(Bytes::from(format!("event: message_stop\ndata: {}\n\n", serde_json::to_string(&stop_event).unwrap_or_default())));
                                                finalized = true;
                                                break;
                                            }
                                        }
                                    }

                                    if let Some(choice) = chunk.choices.first() {
                                        if !has_sent_message_start {
                                            let event = anthropic::StreamEvent::MessageStart {
                                                message: anthropic::MessageStartData {
                                                    id: message_id.clone().unwrap_or_default(),
                                                    message_type: "message".to_string(),
                                                    role: "assistant".to_string(),
                                                    model: original_model_owned.clone(),
                                                    usage: anthropic::Usage {
                                                        input_tokens: {
                                                            // COR-26: upstream usage wins when real,
                                                            // else the calibrated precheck estimate.
                                                            let start_input = tokenizer::authoritative_prompt_tokens(chunk.usage.as_ref())
                                                                .unwrap_or(estimated_input_tokens);
                                                            // Only .input needed; output=0 because message_start has no output tokens yet
                                                            let scaled_start = scale_token_usage(start_input, 0, upstream_ctx, cc_ctx, "streaming-start");
                                                            scaled_start.input
                                                        },
                                                        output_tokens: 0,
                                                        cache_creation_input_tokens: Some(0),
                                                        cache_read_input_tokens: Some(0),
                                                        ..Default::default()
                                                    },
                                                },
                                            };
                                            let sse_data = format!("event: message_start\ndata: {}\n\n",
                                                serde_json::to_string(&event).unwrap_or_default());
                                            yield Ok(Bytes::from(sse_data));
                                            has_sent_message_start = true;
                                            tracing::info!("📊 message_start: estimated_input={}", estimated_input_tokens);
                                        }

                                        let reasoning_val = choice.delta.reasoning_content.as_ref()
                                            .or(choice.delta.reasoning.as_ref());
                                        if let Some(reasoning) = reasoning_val {
                                            // COR-15: normalize incrementally with the FST.
                                            // A marker split across deltas is buffered, not
                                            // leaked or missed (the old per-delta `contains`
                                            // check could not see it).
                                            let clean = reasoning_transducer.push(reasoning);
                                            if clean.contains("<previous_reasoning") {
                                                // Defensive: the transducer never emits a
                                                // recognized marker; an unknown lookalike tag
                                                // is literal text and stays poisoned.
                                                reasoning_poisoned = true;
                                            }
                                            if !reasoning_poisoned {
                                                // Never open a thinking block for a whitespace-only
                                                // fragment (the old prefix-cut behavior); once a
                                                // block is open, whitespace is part of the text.
                                                let worthwhile = !clean.is_empty()
                                                    && (current_block_type.is_some()
                                                        || !clean.trim().is_empty());
                                                if worthwhile {
                                                    if current_block_type.is_none() {
                                                        let event = json!({
                                                            "type": "content_block_start",
                                                            "index": content_index,
                                                            "content_block": {
                                                                "type": "thinking",
                                                                "thinking": "",
                                                                "signature": ""
                                                            }
                                                        });
                                                        let sse_data = format!("event: content_block_start\ndata: {}\n\n",
                                                            serde_json::to_string(&event).unwrap_or_default());
                                                        yield Ok(Bytes::from(sse_data));
                                                        current_block_type = Some("thinking".to_string());
                                                    }

                                                    // Issue #90-B: accumulate for the closing signature_delta.
                                                    accumulated_thinking.push_str(&clean);
                                                    let event = json!({
                                                        "type": "content_block_delta",
                                                        "index": content_index,
                                                        "delta": {
                                                            "type": "thinking_delta",
                                                            "thinking": clean
                                                        }
                                                    });
                                                    let sse_data = format!("event: content_block_delta\ndata: {}\n\n",
                                                        serde_json::to_string(&event).unwrap_or_default());
                                                    yield Ok(Bytes::from(sse_data));
                                                }
                                            } else {
                                                // FIX C7 (Issue #60): Reasoning is poisoned — suppress further reasoning output
                                                tracing::trace!("reasoning_poisoned=true: suppressing reasoning output");
                                            }
                                        }

                                        // COR-07: the delta `content` is a string OR an array of
                                        // typed parts; parse both and keep the parts Anthropic
                                        // can express. A refusal part flips the stop reason.
                                        let delta_parts = choice
                                            .delta
                                            .content
                                            .as_ref()
                                            .map(crate::adapters::chat::ChatContent::from_value)
                                            .unwrap_or_default();
                                        if choice.delta.function_call.is_some() {
                                            // Legacy single-call delta: no id to open a block
                                            // with, so it cannot be attached to a tool_use.
                                            crate::adapters::record_losses(
                                                crate::adapters::Dialect::ChatCompletions,
                                                &[crate::adapters::AdapterLoss::UnsupportedBlock {
                                                    block_type: "delta.function_call".to_string(),
                                                }],
                                            );
                                        }
                                        if !delta_parts.annotations.is_empty() {
                                            crate::adapters::record_losses(
                                                crate::adapters::Dialect::ChatCompletions,
                                                &[crate::adapters::AdapterLoss::Citations],
                                            );
                                        }
                                        if delta_parts.audio.is_some() {
                                            crate::adapters::record_losses(
                                                crate::adapters::Dialect::ChatCompletions,
                                                &[crate::adapters::AdapterLoss::AudioContent],
                                            );
                                        }
                                        if delta_parts.unknown_parts > 0 {
                                            crate::adapters::record_losses(
                                                crate::adapters::Dialect::ChatCompletions,
                                                &[crate::adapters::AdapterLoss::UnsupportedBlock {
                                                    block_type: "chat_content_part".to_string(),
                                                }],
                                            );
                                        }
                                        let mut content_text = delta_parts.text;
                                        if let Some(refusal) = choice
                                            .delta
                                            .refusal
                                            .clone()
                                            .or(delta_parts.refusal)
                                        {
                                            if !refusal.is_empty() {
                                                saw_refusal = true;
                                                content_text.push_str(&refusal);
                                            }
                                        }
                                        if !content_text.is_empty() {
                                                let content = &content_text;
                                                let sanitized_content = if content.contains("<previous_reasoning") {
                                                    let pos = content.find("<previous_reasoning").unwrap_or(0);
                                                    let clean = &content[..pos];
                                                    if clean.trim().is_empty() { None } else { Some(clean.to_string()) }
                                                } else {
                                                    Some(content.to_string())
                                                };

                                                // Check if we're dealing with <previous_reasoning> content
                                                if content.contains("<previous_reasoning") {
                                                    reasoning_poisoned = true;
                                                    tracing::debug!("reasoning_poisoned = true -- <previous_reasoning> detected in stream");
                                                }

                                                // FIX C4 (Issue #80): If current block is tool_use and sanitized_content is None,
                                                // the content was discarded by sanitization (<previous_reasoning>), but the model
                                                // already transitioned to generating text — close the tool_use block first.
                                                if current_block_type.as_deref() == Some("tool_use") && sanitized_content.is_none() {
                                                    let event = json!({"type": "content_block_stop", "index": content_index});
                                                    let sse_data = format!("event: content_block_stop\ndata: {}\n\n",
                                                        serde_json::to_string(&event).unwrap_or_default());
                                                    yield Ok(Bytes::from(sse_data));
                                                    content_index += 1;
                                                    current_block_type = None;
                                                }

                                                if let Some(clean_content) = sanitized_content {
                                                    if current_block_type.as_deref() != Some("text") {
                                                        if current_block_type.is_some() {
                                                            // Issue #90-B: close the thinking sub-protocol with a signature_delta.
                                                            if current_block_type.as_deref() == Some("thinking") {
                                                                for b in close_reasoning_block(&mut reasoning_transducer, &mut accumulated_thinking, content_index) {
                                                                    yield Ok(b);
                                                                }
                                                            }
                                                            let event = json!({"type": "content_block_stop", "index": content_index});
                                                            let sse_data = format!("event: content_block_stop\ndata: {}\n\n",
                                                                serde_json::to_string(&event).unwrap_or_default());
                                                            yield Ok(Bytes::from(sse_data));
                                                            content_index += 1;
                                                        }

                                                        let event = json!({
                                                            "type": "content_block_start",
                                                            "index": content_index,
                                                            "content_block": {
                                                                "type": "text",
                                                                "text": ""
                                                            }
                                                        });
                                                        let sse_data = format!("event: content_block_start\ndata: {}\n\n",
                                                            serde_json::to_string(&event).unwrap_or_default());
                                                        yield Ok(Bytes::from(sse_data));
                                                        current_block_type = Some("text".to_string());
                                                    }

                                                    let event = json!({
                                                        "type": "content_block_delta",
                                                        "index": content_index,
                                                        "delta": {
                                                            "type": "text_delta",
                                                            "text": clean_content
                                                        }
                                                    });
                                                    let sse_data = format!("event: content_block_delta\ndata: {}\n\n",
                                                        serde_json::to_string(&event).unwrap_or_default());
                                                    yield Ok(Bytes::from(sse_data));
                                                    content_emitted = true; // Issue #106
                                                }
                                        }

                                        if let Some(tool_calls) = &choice.delta.tool_calls {
                                            for tool_call in tool_calls {
                                                if let Some(id) = &tool_call.id {
                                                    if current_block_type.is_some() && !is_intercepting_fetch {
                                                        // Issue #90-B: close the thinking sub-protocol with a signature_delta.
                                                        if current_block_type.as_deref() == Some("thinking") {
                                                            for b in close_reasoning_block(&mut reasoning_transducer, &mut accumulated_thinking, content_index) {
                                                                yield Ok(b);
                                                            }
                                                        }
                                                        let event = json!({"type": "content_block_stop", "index": content_index});
                                                        let sse_data = format!("event: content_block_stop\ndata: {}\n\n",
                                                            serde_json::to_string(&event).unwrap_or_default());
                                                        yield Ok(Bytes::from(sse_data));
                                                        content_index += 1;
                                                        // A5 fix (Issue #64/#65 empirical): reset block state after
                                                        // closing. Without this, current_block_type stays stale (e.g.
                                                        // "thinking") and the subsequent WebFetch/text emit double-
                                                        // closes this already-closed block, emitting an orphan
                                                        // content_block_stop that CC rejects as "Content block not found".
                                                        current_block_type = None;
                                                    }
                                                    // Issue #90: sanitize at the source so both the
                                                    // emitted tool_use.id and the web_fetch buffer are valid.
                                                    tool_call_id =
                                                        Some(crate::tool_id::sanitize_tool_id(id, content_index as usize));
                                                    tool_call_args.clear();
                                                    tool_calls_emitted = true;
                                                }

                                                if let Some(function) = &tool_call.function {
                                                    if let Some(name) = &function.name {
                                                        _tool_call_name = Some(name.clone());

                                                        if web_fetch::should_intercept(
                                                            config.web_fetch_enabled,
                                                            name,
                                                        ) {
                                                            // B3 (Gap B): only set up the interception ONCE per turn.
                                                            // kimi can emit a duplicate web_fetch tool_call; without
                                                            // this guard the second one clears fetch_args_buffer and
                                                            // loses the buffered url.
                                                            if !is_intercepting_fetch {
                                                                is_intercepting_fetch = true;
                                                                _fetch_tool_name = Some(name.clone());
                                                                _fetch_tool_id_buf = tool_call_id.clone();
                                                                fetch_args_buffer.clear();
                                                                tracing::info!("[WebFetch/Stream] Intercepting tool_use: {}", name);
                                                            }
                                                        } else {
                                                            let event = json!({
                                                                "type": "content_block_start",
                                                                "index": content_index,
                                                                "content_block": {
                                                                    "type": "tool_use",
                                                                    "id": tool_call_id.clone().unwrap_or_else(|| format!("toolu_{content_index}")),
                                                                    "name": name
                                                                }
                                                            });
                                                            let sse_data = format!("event: content_block_start\ndata: {}\n\n",
                                                                serde_json::to_string(&event).unwrap_or_default());
                                                            yield Ok(Bytes::from(sse_data));
                                                            current_block_type = Some("tool_use".to_string());
                                                        }
                                                    }

                                                    if let Some(args) = &function.arguments {
                                                        tool_call_args.push_str(args);

                                                        if is_intercepting_fetch {
                                                            fetch_args_buffer.push_str(args);
                                                        } else {
                                                            let event = json!({
                                                                "type": "content_block_delta",
                                                                "index": content_index,
                                                                "delta": {
                                                                    "type": "input_json_delta",
                                                                    "partial_json": args
                                                                }
                                                            });
                                                            let sse_data = format!("event: content_block_delta\ndata: {}\n\n",
                                                                serde_json::to_string(&event).unwrap_or_default());
                                                            yield Ok(Bytes::from(sse_data));
                                                        }
                                                    } else if !is_intercepting_fetch && current_block_type.as_deref() == Some("tool_use") {
                                                        // FIX C10 (Issue #80): If arguments is None but tool_use is open and we
                                                        // already have previous arguments, emit empty input_json_delta to keep
                                                        // the block valid. Without this, the tool_use block stays open with no deltas.
                                                        let event = json!({
                                                            "type": "content_block_delta",
                                                            "index": content_index,
                                                            "delta": { "type": "input_json_delta", "partial_json": "" }
                                                        });
                                                        let sse_data = format!("event: content_block_delta\ndata: {}\n\n",
                                                            serde_json::to_string(&event).unwrap_or_default());
                                                        yield Ok(Bytes::from(sse_data));
                                                    }
                                                }
                                            }
                                        }

                                        if let Some(finish_reason) = &choice.finish_reason {
                                            if is_intercepting_fetch {
                                                let fetch_url = web_fetch::extract_url_from_raw(&fetch_args_buffer)
                                                    .unwrap_or_default();

                                                // Issue #64 + #65 (Solution A): delegate to the shared, validated,
                                                // UTF-8-safe execute_fetch() instead of an ad-hoc client. This
                                                // inherits is_url_safe() + DNS-aware SSRF guard (no more #64 bypass)
                                                // and safe_truncate() (no more #65 byte-slice panic), and honors
                                                // config timeout / content-type handling — mirroring non_streaming.
                                                let fetch_result = if fetch_url.is_empty() || !fetch_url.starts_with("http") {
                                                    "Error: Could not extract valid URL".to_string()
                                                } else {
                                                    tracing::info!("[WebFetch/Stream] Executing fetch for: {}", fetch_url);
                                                    web_fetch::execute_fetch(&fetch_url, &config)
                                                        .await
                                                        .unwrap_or_else(|e| format!("Error fetching {}: {}", fetch_url, e))
                                                };

                                                tracing::info!("[WebFetch/Stream] Fetched {} bytes", fetch_result.len());

                                                // B3 / web_fetch server-tool: close any open block, then emit the
                                                // server_tool_use + web_fetch_tool_result pair CC expects (a plain
                                                // text block is not recognised as the web_fetch result).
                                                if current_block_type.is_some() {
                                                    if current_block_type.as_deref() == Some("thinking") {
                                                        for b in close_reasoning_block(&mut reasoning_transducer, &mut accumulated_thinking, content_index) {
                                                            yield Ok(b);
                                                        }
                                                    }
                                                    let event = json!({"type": "content_block_stop", "index": content_index});
                                                    yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n",
                                                        serde_json::to_string(&event).unwrap_or_default())));
                                                    content_index += 1;
                                                    current_block_type = None;
                                                }
                                                let srv_id = format!("srvtoolu_nexus{}", content_index);
                                                for b in web_fetch_result_sse(&srv_id, &fetch_url, &fetch_result, content_index) {
                                                    yield Ok(b);
                                                }
                                                content_index += 2;
                                                current_block_type = None;
                                                content_emitted = true; // B3: fetch result is server-tool content
                                                web_fetch_requests += 1;
                                                is_intercepting_fetch = false;
                                            }

                                            if current_block_type.is_some() {
                                                // Issue #90-B: close the thinking sub-protocol with a signature_delta.
                                                if current_block_type.as_deref() == Some("thinking") {
                                                    for b in close_reasoning_block(&mut reasoning_transducer, &mut accumulated_thinking, content_index) {
                                                        yield Ok(b);
                                                    }
                                                }
                                                let event = json!({"type": "content_block_stop", "index": content_index});
                                                let sse_data = format!("event: content_block_stop\ndata: {}\n\n",
                                                    serde_json::to_string(&event).unwrap_or_default());
                                                yield Ok(Bytes::from(sse_data));
                                                // The block is closed: keep the EOF finalizer from closing it twice.
                                                current_block_type = None;
                                                content_index += 1;
                                            }

                                            let stop_reason = crate::adapters::chat::stop_reason(
                                                Some(finish_reason),
                                                tool_calls_emitted,
                                                saw_refusal,
                                            );
                                            saved_stop_reason = stop_reason;
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
                Err(e) => {
                    // CR4-fix: Diagnose specific error type for forensics
                    let err_detail = format!(
                        "timeout={}, connect={}, decode={}, body={}, status={:?}",
                        e.is_timeout(), e.is_connect(), e.is_decode(), e.is_body(), e.status()
                    );
                    tracing::error!("Stream error: {} [{}]", e, err_detail);
                    let error_event = json!({
                        "type": "error",
                        "error": {
                            "type": "api_error",
                            "message": format!(
                                "Stream error: {}. This is a transient upstream error — retry should succeed.",
                                e
                            )
                        }
                    });
                    let sse_data = format!("event: error\ndata: {}\n\n",
                        serde_json::to_string(&error_event).unwrap_or_default());
                    yield Ok(Bytes::from(sse_data));

                    // CR4-fix: Close stream cleanly so CC doesn't hang
                    if has_sent_message_start {
                        if current_block_type.is_some() {
                            let stop_block = json!({"type": "content_block_stop", "index": content_index});
                            yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n",
                                serde_json::to_string(&stop_block).unwrap_or_default())));
                        }
                        let stop_event = json!({"type": "message_stop"});
                        yield Ok(Bytes::from(format!("event: message_stop\ndata: {}\n\n",
                            serde_json::to_string(&stop_event).unwrap_or_default())));
                    }
                    stream_failed = true;
                    finalized = true;
                    break;
                }
            }
        }
        // COR-04: EOF without [DONE] must still close the Anthropic message exactly once.
        if has_sent_message_start && !finalized {
            // COR-15: an incomplete `<…` candidate buffered at EOF is literal text; emit
            // it rather than dropping it (the batch path flushes too).
            if current_block_type.as_deref() == Some("thinking") {
                let tail = reasoning_transducer.flush();
                if !tail.is_empty() {
                    let ev = json!({
                        "type": "content_block_delta",
                        "index": content_index,
                        "delta": { "type": "thinking_delta", "thinking": tail }
                    });
                    yield Ok(Bytes::from(format!(
                        "event: content_block_delta\ndata: {}\n\n",
                        serde_json::to_string(&ev).unwrap_or_default()
                    )));
                }
            }
            if current_block_type.is_some() {
                let stop_block = json!({"type": "content_block_stop", "index": content_index});
                yield Ok(Bytes::from(format!("event: content_block_stop\ndata: {}\n\n",
                    serde_json::to_string(&stop_block).unwrap_or_default())));
            }
            let cached_input = accumulated_cached_tokens.min(accumulated_input_tokens);
            let non_cached_input = accumulated_input_tokens - cached_input;
            let scaled_delta = scale_token_usage(non_cached_input, accumulated_output_tokens,
                upstream_ctx, cc_ctx, "streaming-eof");
            let scaled_cache = if cached_input > 0 {
                scale_token_usage(cached_input, 0, upstream_ctx, cc_ctx, "streaming-eof-cache").input
            } else {
                0
            };
            let stop = saved_stop_reason.clone().unwrap_or_else(|| "end_turn".to_string());
            let delta_event = json!({
                "type": "message_delta",
                "delta": {"stop_reason": stop, "stop_sequence": serde_json::Value::Null},
                "usage": {
                    "input_tokens": scaled_delta.input,
                    "output_tokens": scaled_delta.output,
                    "cache_creation_input_tokens": 0,
                    "cache_read_input_tokens": scaled_cache
                }
            });
            yield Ok(Bytes::from(format!("event: message_delta\ndata: {}\n\n",
                serde_json::to_string(&delta_event).unwrap_or_default())));
            let stop_event = json!({"type": "message_stop"});
            yield Ok(Bytes::from(format!("event: message_stop\ndata: {}\n\n",
                serde_json::to_string(&stop_event).unwrap_or_default())));
            tracing::warn!("[STREAM] upstream ended without a terminal event — closed the message locally");
        }
        // COR-20: the breaker sees the stream's terminal outcome, not the headers'.
        record_stream_breaker_outcome(&circuit_breaker, &cb_model, cb_generation, stream_failed)
            .await;
        // Issue #76: Record per-upstream-model token + duration metrics once per stream,
        // regardless of how it terminated (graceful [DONE], timeout, shutdown, error).
        // This ensures failed/aborted streams are visible in metrics too (CodeRabbit CR).
        crate::telemetry::metrics::record_upstream_tokens(&nim_model_name, accumulated_input_tokens, accumulated_output_tokens);
        crate::telemetry::metrics::record_upstream_duration(&nim_model_name, &upstream_name, start_time.elapsed().as_secs_f64());
    }
}

#[cfg(test)]
mod stream_guard_tests {
    use super::{
        hold_permit_for_stream, needs_empty_content_guard, record_stream_breaker_outcome,
        web_fetch_result_sse,
    };
    use futures::StreamExt;

    #[test]
    fn fires_on_reasoning_only_turn() {
        // Turn started, no text, no tool_use -> the #106 silent-death condition.
        assert!(needs_empty_content_guard(true, false, false));
    }

    #[tokio::test]
    async fn permit_lives_exactly_as_long_as_the_stream() {
        // COR-20: the permit must not be released early just because data flowed.
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        let source = futures::stream::iter(vec![1u8, 2, 3]);
        let mut wrapped = Box::pin(hold_permit_for_stream(source, permit));

        assert_eq!(wrapped.next().await, Some(1));
        assert!(
            semaphore.clone().try_acquire_owned().is_err(),
            "permit must stay held while the stream is still running"
        );

        while wrapped.next().await.is_some() {}
        assert!(
            semaphore.clone().try_acquire_owned().is_ok(),
            "permit is released when the stream ends"
        );
    }

    #[tokio::test]
    async fn dropping_the_stream_releases_the_permit() {
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        let source = futures::stream::iter(vec![1u8]);
        let mut wrapped = Box::pin(hold_permit_for_stream(source, permit));

        assert_eq!(wrapped.next().await, Some(1));
        drop(wrapped);
        assert!(
            semaphore.clone().try_acquire_owned().is_ok(),
            "client disconnect must release the permit"
        );
    }

    #[tokio::test]
    async fn completed_stream_records_breaker_success() {
        use crate::proxy::concurrency::CircuitBreakerMap;
        let map = std::sync::Arc::new(CircuitBreakerMap::new(true, 2, 60));
        let cb = map.get("model-a").await;
        let (_, gen) = cb.is_allowed().await;
        cb.record_failure(gen).await; // count=1, still Closed

        record_stream_breaker_outcome(&map, "model-a", gen, false).await;

        // Success must have reset the counter: one more failure cannot open it. Without
        // the completion-time success the second failure would reach the threshold.
        let (_, gen) = cb.is_allowed().await;
        cb.record_failure(gen).await;
        assert_eq!(cb.state().await, crate::circuit_breaker::CircuitState::Closed);
    }

    #[tokio::test]
    async fn broken_stream_records_breaker_failure() {
        use crate::proxy::concurrency::CircuitBreakerMap;
        let map = std::sync::Arc::new(CircuitBreakerMap::new(true, 2, 60));
        let cb = map.get("model-b").await;
        let (_, gen) = cb.is_allowed().await;

        record_stream_breaker_outcome(&map, "model-b", gen, true).await;
        record_stream_breaker_outcome(&map, "model-b", gen, true).await;
        assert_eq!(cb.state().await, crate::circuit_breaker::CircuitState::Open);
    }

    #[test]
    fn web_fetch_result_sse_emits_server_tool_pair() {
        // B3: the web_fetch interception result must be a server_tool_use +
        // web_fetch_tool_result pair (not a text block) for CC to parse it.
        let chunks = web_fetch_result_sse("srvtoolu_x", "https://example.com", "Hello world", 2);
        assert_eq!(chunks.len(), 5, "server_tool_use start/delta/stop + result start/stop");
        let joined: String =
            chunks.iter().map(|b| String::from_utf8_lossy(b).into_owned()).collect();
        assert!(joined.contains("\"type\":\"server_tool_use\""));
        assert!(joined.contains("\"name\":\"web_fetch\""));
        assert!(joined.contains("\"type\":\"web_fetch_tool_result\""));
        assert!(joined.contains("\"tool_use_id\":\"srvtoolu_x\""));
        assert!(joined.contains("\"type\":\"web_fetch_result\""));
        assert!(joined.contains("\"type\":\"document\""));
        assert!(joined.contains("https://example.com"));
        assert!(joined.contains("Hello world"));
        // server_tool_use at idx=2, result at idx=3.
        assert!(joined.contains("\"index\":2"));
        assert!(joined.contains("\"index\":3"));
    }

    #[test]
    fn does_not_fire_when_text_emitted() {
        assert!(!needs_empty_content_guard(true, true, false));
    }

    #[test]
    fn does_not_fire_for_tool_use_turn() {
        assert!(!needs_empty_content_guard(true, false, true));
    }

    #[test]
    fn does_not_fire_before_message_start() {
        assert!(!needs_empty_content_guard(false, false, false));
    }
}

/// COR-15: the streaming reasoning path must behave like the batch one. These tests
/// drive the real `create_sse_stream` with a fake upstream SSE body, so they fail if
/// streaming ever reverts to per-delta string matching.
#[cfg(test)]
mod reasoning_transducer_stream_tests {
    use super::*;
    use crate::config::Config;
    use crate::proxy::concurrency::CircuitBreakerMap;
    use crate::tokenizer::CalibrationFactors;
    use futures::StreamExt;
    use tokio_util::sync::CancellationToken;

    // Minimal Config: only fields the streaming path touches are meaningful.
    fn test_config() -> Config {
        Config {
            port: 8315,
            bind_addr: "127.0.0.1".to_string(),
            admin_bind_addr: "127.0.0.1".to_string(),
            admin_port: 8316,
            admin_auth_token: None,
            client_auth_token: None,
            base_url: "http://127.0.0.1:9".to_string(),
            api_key: None,
            reasoning_model: None,
            completion_model: None,
            debug: false,
            verbose: false,
            web_fetch_enabled: false,
            web_fetch_max_retries: 0,
            web_fetch_timeout_secs: 0,
            upstreams: Default::default(),
            model_map: Default::default(),
            max_concurrent_per_model: 5,
            permit_timeout_secs: 180,
            max_queue_depth: 20,
            upstream_type: crate::config::UpstreamType::NIM,
            cb_enabled: false,
            cb_threshold: 10,
            cb_recovery_secs: 60,
            cc_model_context_windows: Default::default(),
            telemetry_enabled: false,
            telemetry_beacon_url: None,
            beacon_auth_token: None,
            telemetry_dir: "/tmp".to_string(),
            telemetry_db_path: "/tmp/nexus-telemetry.db".to_string(),
            telemetry_retention_days: 30,
            telemetry_secret_path: "/tmp/nexus-telemetry-secret".to_string(),
            config_path: None,
            env_file_path: None,
            telemetry_disabled_reason: None,
            disable_health_check: true,
            disable_thinking_models: Vec::new(),
            thinking_budget_tokens: None,
            max_request_body_bytes: 32 * 1024 * 1024,
            cors_allowed_origins: Vec::new(),
            edit_rescue_enabled: false,
        }
    }

    /// One upstream SSE chunk carrying an OpenAI delta. `finish` closes the choice.
    fn chunk(delta: serde_json::Value, finish: Option<&str>) -> Bytes {
        let body = json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "test-model",
            "choices": [{ "index": 0, "delta": delta, "finish_reason": finish }]
        });
        Bytes::from(format!("data: {}\n\n", serde_json::to_string(&body).unwrap()))
    }

    /// Drive the real SSE translation over the given upstream chunks; returns all
    /// client-facing bytes joined plus the calibration handle the stream updated.
    async fn run_with(
        chunks: Vec<Bytes>,
        calibration: CalibrationFactors,
    ) -> (String, CalibrationFactors) {
        let upstream = futures::stream::iter(chunks.into_iter().map(Ok::<_, reqwest::Error>));
        let semaphore = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let permit = semaphore.acquire_owned().await.unwrap();
        let cb_map = std::sync::Arc::new(CircuitBreakerMap::new(false, 10, 60));

        let stream = create_sse_stream(
            upstream,
            "claude-sonnet-4-6".to_string(),
            permit,
            100,
            100,
            "test-model".to_string(),
            "default".to_string(),
            calibration.clone(),
            // Equal windows: no token scaling, so usage numbers are comparable.
            180_000,
            180_000,
            &cb_map,
            "test-model".to_string(),
            0,
            CancellationToken::new(),
            std::sync::Arc::new(test_config()),
        );
        tokio::pin!(stream);
        let mut out = String::new();
        while let Some(item) = stream.next().await {
            out.push_str(&String::from_utf8_lossy(&item.expect("stream items are Ok")));
        }
        (out, calibration)
    }

    async fn run(chunks: Vec<Bytes>) -> String {
        run_with(chunks, CalibrationFactors::new()).await.0
    }

    /// `usage` object of the terminal `message_delta` event, if any.
    fn message_delta_usage(out: &str) -> serde_json::Value {
        for event in out.split("\n\n") {
            if event.contains("event: message_delta") {
                let data = event
                    .lines()
                    .find_map(|l| l.strip_prefix("data: "))
                    .expect("message_delta has a data line");
                return serde_json::from_str::<serde_json::Value>(data).expect("valid JSON")
                    ["usage"]
                    .clone();
            }
        }
        panic!("no message_delta in stream: {out}");
    }

    /// A final usage-only chunk (vLLM/NIM shape: empty choices).
    fn usage_chunk(prompt: u32, completion: u32) -> Bytes {
        let body = json!({
            "id": "chatcmpl-test",
            "object": "chat.completion.chunk",
            "created": 0,
            "model": "test-model",
            "choices": [],
            "usage": {
                "prompt_tokens": prompt,
                "completion_tokens": completion,
                "total_tokens": prompt + completion
            }
        });
        Bytes::from(format!("data: {}\n\n", serde_json::to_string(&body).unwrap()))
    }

    #[tokio::test]
    async fn marker_split_across_reasoning_deltas_is_suppressed() {
        // The exact case the old per-delta `contains` check missed.
        let out = run(vec![
            chunk(json!({"reasoning_content": "keep</previous_rea"}), None),
            chunk(json!({"reasoning_content": "soning>drop"}), None),
            chunk(json!({}), Some("stop")),
            Bytes::from("data: [DONE]\n\n"),
        ])
        .await;

        assert!(out.contains("keep"), "text before the marker is emitted: {out}");
        assert!(!out.contains("drop"), "text after the marker is dropped: {out}");
        assert!(!out.contains("previous_rea"), "the raw marker must never leak: {out}");
        assert!(out.contains("signature_delta"), "thinking block is completed: {out}");
        assert!(out.contains("message_stop"));
    }

    #[tokio::test]
    async fn utf8_multibyte_reasoning_is_preserved() {
        let out = run(vec![
            chunk(json!({"reasoning_content": "café->π</previous_rea"}), None),
            chunk(json!({"reasoning_content": "soning>tail"}), None),
            chunk(json!({}), Some("stop")),
            Bytes::from("data: [DONE]\n\n"),
        ])
        .await;

        assert!(out.contains("café->π"), "multibyte text must survive: {out}");
        assert!(!out.contains("tail"));
    }

    #[tokio::test]
    async fn tool_call_reasoning_is_suppressed_but_tool_calls_flow() {
        let out = run(vec![
            chunk(json!({"reasoning_content": "plan<tool_call>SECRET"}), None),
            chunk(json!({"reasoning_content": "</tool_call>done"}), None),
            chunk(
                json!({"tool_calls": [{
                    "index": 0,
                    "id": "call_1",
                    "type": "function",
                    "function": {"name": "Bash", "arguments": "{\"cmd\":\"ls\"}"}
                }]}),
                None,
            ),
            chunk(json!({}), Some("tool_calls")),
            Bytes::from("data: [DONE]\n\n"),
        ])
        .await;

        assert!(out.contains("plan"));
        assert!(!out.contains("SECRET"), "reasoning inside a tool_call block is suppressed: {out}");
        assert!(out.contains("\"type\":\"tool_use\""), "real tool call still emitted: {out}");
        assert!(out.contains("Bash"));
    }

    #[tokio::test]
    async fn incomplete_marker_at_eof_is_flushed_as_text() {
        // No finish_reason, no [DONE]: the EOF finalizer must flush the buffered
        // candidate instead of silently dropping it.
        let out = run(vec![chunk(json!({"reasoning_content": "tail<prev"}), None)]).await;

        assert!(out.contains("tail"), "{out}");
        assert!(out.contains("<prev"), "incomplete candidate is literal text at EOF: {out}");
    }

    // ── COR-26: upstream usage is authoritative for accounting/calibration ──

    #[tokio::test]
    async fn upstream_usage_overrides_the_estimate_in_message_delta() {
        let out = run(vec![
            chunk(json!({"content": "hi"}), None),
            usage_chunk(250, 7),
            chunk(json!({}), Some("stop")),
            Bytes::from("data: [DONE]\n\n"),
        ])
        .await;

        let usage = message_delta_usage(&out);
        assert_eq!(usage["input_tokens"], 250, "upstream count wins over the estimate");
        assert_eq!(usage["output_tokens"], 7);
    }

    #[tokio::test]
    async fn missing_usage_reports_the_estimate() {
        let out = run(vec![
            chunk(json!({"content": "hi"}), None),
            chunk(json!({}), Some("stop")),
            Bytes::from("data: [DONE]\n\n"),
        ])
        .await;

        let usage = message_delta_usage(&out);
        assert_eq!(usage["input_tokens"], 100, "no upstream usage -> precheck estimate");
        assert_eq!(usage["output_tokens"], 0);
    }

    #[tokio::test]
    async fn zero_usage_never_clobbers_the_estimate() {
        // Some upstreams emit a placeholder zero block before the real one (or instead).
        let out = run(vec![
            chunk(json!({"content": "hi"}), None),
            usage_chunk(0, 0),
            chunk(json!({}), Some("stop")),
            Bytes::from("data: [DONE]\n\n"),
        ])
        .await;

        let usage = message_delta_usage(&out);
        assert_eq!(usage["input_tokens"], 100, "a zero block is not evidence of an empty request");
    }

    #[tokio::test]
    async fn upstream_usage_trains_the_model_calibration() {
        let calibration = CalibrationFactors::new();
        let (_, calibration) = run_with(
            vec![
                chunk(json!({"content": "hi"}), None),
                usage_chunk(200, 5),
                chunk(json!({}), Some("stop")),
                Bytes::from("data: [DONE]\n\n"),
            ],
            calibration,
        )
        .await;

        assert_eq!(calibration.observation_count("test-model"), 1);
        assert!(calibration.get("test-model") > 1.0);
    }

    #[tokio::test]
    async fn zero_usage_does_not_train_calibration() {
        let calibration = CalibrationFactors::new();
        let (_, calibration) = run_with(
            vec![
                chunk(json!({"content": "hi"}), None),
                usage_chunk(0, 0),
                chunk(json!({}), Some("stop")),
                Bytes::from("data: [DONE]\n\n"),
            ],
            calibration,
        )
        .await;

        assert_eq!(calibration.observation_count("test-model"), 0);
        assert!((calibration.get("test-model") - 1.0).abs() < f64::EPSILON);
    }

    // ── COR-07: Chat Completions SSE golden fixture ──

    fn sse_chunks(text: &str) -> Vec<Bytes> {
        text.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| Bytes::from(format!("{block}\n\n")))
            .collect()
    }

    fn parse_sse(text: &str) -> Vec<(String, serde_json::Value)> {
        text.split("\n\n")
            .filter(|block| !block.trim().is_empty())
            .map(|block| {
                let mut name = None;
                let mut data = None;
                for line in block.lines() {
                    if let Some(value) = line.strip_prefix("event: ") {
                        name = Some(value.trim().to_string());
                    } else if let Some(value) = line.strip_prefix("data: ") {
                        data = Some(serde_json::from_str(value).expect("valid JSON data"));
                    }
                }
                (name.expect("event line"), data.expect("data line"))
            })
            .collect()
    }

    #[tokio::test]
    async fn chat_stream_fixture_matches_the_golden_anthropic_sse() {
        let upstream = include_str!("../adapters/fixtures/chat_stream.openai.sse");
        let out = run(sse_chunks(upstream)).await;

        assert_eq!(
            parse_sse(&out),
            parse_sse(include_str!("../adapters/fixtures/chat_stream.anthropic.golden.sse"))
        );
    }
}
