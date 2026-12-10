//! COR-07: contract tests for the native Anthropic Messages passthrough.
//!
//! Deterministic table tests (the crate has no `proptest`): every Anthropic
//! block/event type the relay can see is enumerated, plus malformed inputs and
//! the two handler-level contracts (wiremock).

use std::sync::Arc;

use axum::http::HeaderMap;
use bytes::Bytes;
use serde_json::{json, Value};

use super::*;
use crate::proxy::headers::ClientHeaders;
use crate::proxy::sse::SseEvent;

// ═══════════════════════════════════════════════════════════════════════════════
// Helpers
// ═══════════════════════════════════════════════════════════════════════════════

fn event(name: &str, data: Value) -> SseEvent {
    SseEvent { event: Some(name.to_string()), data: data.to_string() }
}

fn raw_event(name: &str, data: &str) -> SseEvent {
    SseEvent { event: Some(name.to_string()), data: data.to_string() }
}

fn raw_event_data(data: &str) -> SseEvent {
    SseEvent { event: None, data: data.to_string() }
}

fn relayed(relay: &mut AnthropicRelay, event: &SseEvent) -> String {
    let out = relay.on_event(event);
    assert_eq!(out.len(), 1, "every event is relayed exactly once");
    String::from_utf8(out[0].to_vec()).expect("relay output is UTF-8")
}

/// Extract the single `data:` payload from one relayed event block.
fn data_of(block: &str) -> Value {
    let line = block
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or_else(|| panic!("no data line in {block:?}"));
    serde_json::from_str(line).unwrap_or_else(|e| panic!("invalid relayed JSON {line:?}: {e}"))
}

// ═══════════════════════════════════════════════════════════════════════════════
// Request contract
// ═══════════════════════════════════════════════════════════════════════════════

/// Every request-level field a native Anthropic client can send, including the
/// ones the typed model does not represent. Only `model` may change.
fn kitchen_sink_request() -> Value {
    json!({
        "model": "claude-sonnet-4-6",
        "max_tokens": 4096,
        "stream": true,
        "system": [
            {"type": "text", "text": "system prompt", "cache_control": {"type": "ephemeral"}}
        ],
        "messages": [
            {
                "role": "user",
                "content": [
                    {"type": "text", "text": "hello", "cache_control": {"type": "ephemeral"}},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "AAAA"}, "cache_control": {"type": "ephemeral"}},
                    {"type": "tool_result", "tool_use_id": "toolu_1", "content": [{"type": "text", "text": "tool output"}], "cache_control": {"type": "ephemeral"}},
                    {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "x"}},
                    {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [{"type": "web_search_result", "url": "https://example.com", "title": "t"}]},
                    {"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_2", "content": {"type": "web_fetch_result", "url": "https://example.com", "content": {"type": "document", "source": {"type": "text", "media_type": "text/plain", "data": "doc"}}}},
                    {"type": "mcp_tool_use", "id": "mcp_1", "name": "m", "server_name": "s", "input": {}},
                    {"type": "redacted_thinking", "data": "opaque"},
                    {"type": "future_block", "whatever": {"nested": true}}
                ]
            },
            {
                "role": "assistant",
                "content": [
                    {"type": "thinking", "thinking": "plan", "signature": "sig"},
                    {"type": "tool_use", "id": "toolu_2", "name": "Bash", "input": {"cmd": "ls"}, "cache_control": {"type": "ephemeral"}}
                ]
            }
        ],
        "tools": [
            {"name": "Bash", "input_schema": {"type": "object", "properties": {"cmd": {"type": "string"}}}},
            {"type": "web_search_20250305", "name": "web_search", "max_uses": 5},
            {"type": "web_fetch_20250910", "name": "web_fetch"}
        ],
        "thinking": {"type": "enabled", "budget_tokens": 1024},
        "context_management": {"edits": [{"type": "clear_tool_uses_20250919"}]},
        "metadata": {"user_id": "user-1"},
        "top_k": 5,
        "top_p": 0.9,
        "temperature": 1.0,
        "stop_sequences": ["STOP"],
        "output_config": {"effort": "high"},
        "unknown_top_level": {"a": 1}
    })
}

#[test]
fn request_body_changes_only_the_model() {
    let original = kitchen_sink_request();
    let raw = serde_json::to_vec(&original).expect("request serializes");

    let sent = prepare_request_body(&raw, "vendor/model-1").expect("valid request");

    let mut expected = original;
    expected["model"] = json!("vendor/model-1");
    assert_eq!(sent, expected, "every field except model must survive verbatim");
}

#[test]
fn request_body_keeps_cache_control_on_non_text_blocks() {
    let raw = serde_json::to_vec(&kitchen_sink_request()).expect("request serializes");
    let sent = prepare_request_body(&raw, "m").expect("valid request");

    assert_eq!(sent["messages"][0]["content"][1]["cache_control"]["type"], "ephemeral");
    assert_eq!(sent["messages"][0]["content"][2]["cache_control"]["type"], "ephemeral");
    assert_eq!(sent["messages"][1]["content"][1]["cache_control"]["type"], "ephemeral");
}

#[test]
fn request_body_rejects_malformed_json() {
    assert!(matches!(prepare_request_body(b"{not json", "m"), Err(ProxyError::Transform(_))));
}

#[test]
fn request_body_rejects_non_object_json() {
    assert!(matches!(prepare_request_body(b"[1,2,3]", "m"), Err(ProxyError::Transform(_))));
}

#[test]
fn every_request_block_type_survives_the_request_rewrite() {
    // Enumerate the block types the Messages API accepts today plus one future type.
    // The relay forwards the raw JSON, so none of them can be lost by construction.
    let block_types = [
        "text",
        "image",
        "tool_use",
        "tool_result",
        "thinking",
        "redacted_thinking",
        "server_tool_use",
        "web_search_tool_result",
        "web_fetch_tool_result",
        "web_search_tool_result_error",
        "mcp_tool_use",
        "mcp_tool_result",
        "container_upload",
        "bash_code_execution_tool_result",
        "text_editor_code_execution_tool_result",
        "document",
        "search_result",
        "future_block_2099",
    ];
    for kind in block_types {
        let block = json!({
            "type": kind,
            "payload": {"kept": true},
            "cache_control": {"type": "ephemeral"}
        });
        let original = json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 16,
            "messages": [{"role": "user", "content": [block]}]
        });
        let raw = serde_json::to_vec(&original).expect("request serializes");
        let sent = prepare_request_body(&raw, "vendor/model-1").expect("valid request");
        assert_eq!(
            sent["messages"][0]["content"][0], original["messages"][0]["content"][0],
            "block type {kind} must survive verbatim"
        );
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Header contract
// ═══════════════════════════════════════════════════════════════════════════════

fn client_headers(beta: Option<&str>, version: Option<&str>) -> ClientHeaders {
    ClientHeaders {
        anthropic_beta: beta.map(str::to_string),
        anthropic_version: version.map(str::to_string),
    }
}

fn anthropic_provider() -> crate::provider::anthropic::AnthropicPassthroughProvider {
    crate::provider::anthropic::AnthropicPassthroughProvider::new("test", "http://upstream")
}

#[test]
fn upstream_headers_are_native() {
    let headers = upstream_headers(
        &anthropic_provider(),
        Some("sk-ant-test"),
        &client_headers(
            Some("interleaved-thinking-2025-05-14,compact-2026-01-12"),
            Some("2024-10-22"),
        ),
    );

    let find = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(find("x-api-key"), Some("sk-ant-test"));
    assert_eq!(find("anthropic-version"), Some("2024-10-22"));
    let beta = find("anthropic-beta").expect("beta header");
    assert!(beta.contains("prompt-caching-scope-2026-01-05"), "{beta}");
    assert!(beta.contains("interleaved-thinking-2025-05-14"), "{beta}");
    assert!(beta.contains("compact-2026-01-12"), "{beta}");
    assert!(
        headers.iter().all(|(k, v)| k != "authorization" && !v.contains("Bearer")),
        "native Anthropic auth is x-api-key, never a Bearer token: {headers:?}"
    );
}

#[test]
fn upstream_headers_default_version_and_minimum_beta() {
    let headers = upstream_headers(&anthropic_provider(), None, &client_headers(None, None));
    let find = |name: &str| headers.iter().find(|(k, _)| k == name).map(|(_, v)| v.as_str());
    assert_eq!(find("anthropic-version"), Some("2023-06-01"));
    assert_eq!(find("anthropic-beta"), Some("prompt-caching-scope-2026-01-05"));
    assert_eq!(find("x-api-key"), None, "no key configured -> no header");
}

#[test]
fn event_encoding_preserves_names() {
    assert_eq!(
        encode_event(Some("ping"), "{\"type\":\"ping\"}"),
        "event: ping\ndata: {\"type\":\"ping\"}\n\n"
    );
    assert_eq!(encode_event(None, "{}"), "data: {}\n\n");
}

#[test]
fn event_encoding_preserves_multiline_data() {
    // SSE joins multiple data lines with '\n'; re-encoding must keep one field per
    // line so the client reconstructs the exact payload.
    assert_eq!(encode_event(Some("x"), "a\nb"), "event: x\ndata: a\ndata: b\n\n");
}

#[test]
fn keepalive_is_a_native_ping() {
    assert_eq!(
        keepalive_event(),
        Bytes::from_static(b"event: ping\ndata: {\"type\":\"ping\"}\n\n")
    );
}

// ═══════════════════════════════════════════════════════════════════════════════
// SSE relay: every Anthropic block/event type is relayed verbatim
// ═══════════════════════════════════════════════════════════════════════════════

/// One representative payload per content-block type (start/delta/stop), plus
/// the message-level events and a future/unknown event. The relay must not
/// interpret any of them.
fn block_payloads() -> Vec<(&'static str, &'static str, Value)> {
    let starts = [
        "text",
        "tool_use",
        "thinking",
        "redacted_thinking",
        "server_tool_use",
        "web_search_tool_result",
        "web_fetch_tool_result",
        "web_search_tool_result_error",
        "mcp_tool_use",
        "mcp_tool_result",
        "container_upload",
        "bash_code_execution_tool_result",
        "text_editor_code_execution_tool_result",
        "future_block_2099",
    ];
    let deltas = [
        json!({"type": "text_delta", "text": "hi"}),
        json!({"type": "input_json_delta", "partial_json": "{\"cmd\":"}),
        json!({"type": "thinking_delta", "thinking": "hmm"}),
        json!({"type": "signature_delta", "signature": "opaque"}),
        json!({"type": "citations_delta", "citation": {"type": "web_search_result_location", "url": "https://example.com"}}),
        json!({"type": "future_delta_2099", "payload": [1, 2, 3]}),
    ];

    let mut out: Vec<(&'static str, &'static str, Value)> = Vec::new();
    for (i, kind) in starts.iter().enumerate() {
        out.push((
            "content_block_start",
            "content_block_start",
            json!({"type": "content_block_start", "index": i, "content_block": {"type": kind, "extra": {"kept": true}}}),
        ));
    }
    for (i, delta) in deltas.into_iter().enumerate() {
        out.push((
            "content_block_delta",
            "content_block_delta",
            json!({"type": "content_block_delta", "index": i, "delta": delta}),
        ));
    }
    out.push((
        "content_block_stop",
        "content_block_stop",
        json!({"type": "content_block_stop", "index": 0}),
    ));
    out.push((
        "message_delta",
        "message_delta",
        json!({"type": "message_delta", "delta": {"stop_reason": "tool_use", "stop_sequence": null}, "usage": {"output_tokens": 12}}),
    ));
    out.push(("message_stop", "message_stop", json!({"type": "message_stop"})));
    out.push(("ping", "ping", json!({"type": "ping"})));
    out.push((
        "error",
        "error",
        json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
    ));
    out.push((
        "future_event_2099",
        "future_event_2099",
        json!({"type": "future_event_2099", "nested": {"kept": true}}),
    ));
    out
}

#[test]
fn every_native_event_is_relayed_verbatim() {
    for (event_name, _, data) in block_payloads() {
        // `error` is terminal for the prototype relay but still relayed verbatim.
        let mut relay = AnthropicRelay::new("claude-sonnet-4-6");
        let input = event(event_name, data.clone());
        let output = relayed(&mut relay, &input);
        assert_eq!(
            output,
            encode_event(Some(event_name), &data.to_string()),
            "event {event_name} must be relayed unchanged"
        );
    }
}

#[test]
fn event_without_a_name_is_relayed_as_data_only() {
    let mut relay = AnthropicRelay::new("m");
    let output = relayed(&mut relay, &raw_event_data("{\"type\":\"ping\"}"));
    assert_eq!(output, "data: {\"type\":\"ping\"}\n\n");
}

// ═══════════════════════════════════════════════════════════════════════════════
// SSE relay: message_start model identity
// ═══════════════════════════════════════════════════════════════════════════════

fn message_start() -> Value {
    json!({
        "type": "message_start",
        "message": {
            "id": "msg_01",
            "type": "message",
            "role": "assistant",
            "model": "vendor/model-1",
            "content": [],
            "stop_reason": null,
            "stop_sequence": null,
            "usage": {
                "input_tokens": 100,
                "output_tokens": 1,
                "cache_creation_input_tokens": 10,
                "cache_read_input_tokens": 40,
                "cache_creation": {"ephemeral_5m_input_tokens": 10},
                "server_tool_use": {"web_search_requests": 1},
                "service_tier": "standard"
            }
        }
    })
}

#[test]
fn message_start_rewrites_only_the_model() {
    let mut relay = AnthropicRelay::new("claude-sonnet-4-6");
    let input = message_start();
    let output = relayed(&mut relay, &event("message_start", input.clone()));
    let relayed_data = data_of(&output);

    assert_eq!(relayed_data["message"]["model"], "claude-sonnet-4-6");

    let mut expected = input;
    expected["message"]["model"] = json!("claude-sonnet-4-6");
    assert_eq!(relayed_data, expected, "only model changes; usage and ids survive");
    assert!(output.starts_with("event: message_start\n"), "{output}");
}

#[test]
fn message_start_without_model_is_verbatim() {
    let mut relay = AnthropicRelay::new("claude-sonnet-4-6");
    let mut input = message_start();
    input["message"].as_object_mut().unwrap().remove("model");
    let data = input.to_string();
    let output = relayed(&mut relay, &raw_event("message_start", &data));
    assert_eq!(output, encode_event(Some("message_start"), &data));
}

#[test]
fn malformed_event_json_is_relayed_not_dropped() {
    let mut relay = AnthropicRelay::new("claude-sonnet-4-6");
    let output = relayed(&mut relay, &raw_event("content_block_delta", "{not json"));
    assert_eq!(output, "event: content_block_delta\ndata: {not json\n\n");
    assert_eq!(relay.stats().events, 1);
    assert!(!relay.stats().failed);
}

// ═══════════════════════════════════════════════════════════════════════════════
// SSE relay: usage aggregation
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn usage_aggregates_across_message_events() {
    let mut relay = AnthropicRelay::new("claude-sonnet-4-6");
    relayed(&mut relay, &event("message_start", message_start()));
    relayed(
        &mut relay,
        &event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 7}}),
        ),
    );
    relayed(
        &mut relay,
        &event(
            "message_delta",
            json!({"type": "message_delta", "delta": {"stop_reason": "end_turn"}, "usage": {"output_tokens": 12}}),
        ),
    );

    let usage = &relay.stats().usage;
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.output_tokens, 12);
    assert_eq!(usage.cache_creation_input_tokens, 10);
    assert_eq!(usage.cache_read_input_tokens, 40);
    assert_eq!(usage.web_search_requests, 1);
}

#[test]
fn placeholder_zero_usage_never_clobbers_real_counts() {
    let mut relay = AnthropicRelay::new("m");
    relayed(&mut relay, &event("message_start", message_start()));
    relayed(
        &mut relay,
        &event(
            "message_delta",
            json!({"type": "message_delta", "usage": {"input_tokens": 0, "output_tokens": 5}}),
        ),
    );
    assert_eq!(relay.stats().usage.input_tokens, 100);
    assert_eq!(relay.stats().usage.output_tokens, 5);
}

// ═══════════════════════════════════════════════════════════════════════════════
// SSE relay: truncation and abort finalizers
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn finish_closes_a_truncated_stream() {
    let mut relay = AnthropicRelay::new("m");
    relayed(&mut relay, &event("message_start", message_start()));
    let tail = relay.finish();

    assert_eq!(tail.len(), 2, "error + message_stop");
    let text = String::from_utf8_lossy(&tail[0]).to_string();
    assert!(text.contains("\"type\":\"error\""), "{text}");
    assert!(String::from_utf8_lossy(&tail[1]).contains("message_stop"));
    assert!(relay.stats().message_stopped);
    assert!(relay.stats().failed);
    assert!(relay.finish().is_empty(), "the finalizer is idempotent");
}

#[test]
fn finish_after_message_stop_is_silent() {
    let mut relay = AnthropicRelay::new("m");
    relayed(&mut relay, &event("message_start", message_start()));
    relayed(&mut relay, &event("message_stop", json!({"type": "message_stop"})));
    assert!(relay.finish().is_empty());
    assert!(!relay.stats().failed);
}

#[test]
fn finish_without_any_event_reports_an_empty_stream() {
    let mut relay = AnthropicRelay::new("m");
    let tail = relay.finish();
    assert_eq!(tail.len(), 1);
    assert!(String::from_utf8_lossy(&tail[0]).contains("no message_start"));
}

#[test]
fn finish_after_upstream_error_is_silent() {
    let mut relay = AnthropicRelay::new("m");
    relayed(&mut relay, &event("message_start", message_start()));
    relayed(
        &mut relay,
        &event(
            "error",
            json!({"type": "error", "error": {"type": "overloaded_error", "message": "Overloaded"}}),
        ),
    );
    assert!(relay.finish().is_empty(), "an upstream error event is already terminal");
}

#[test]
fn abort_closes_an_open_message() {
    let mut relay = AnthropicRelay::new("m");
    relayed(&mut relay, &event("message_start", message_start()));
    let out = relay.abort("api_error", "Stream timeout");
    assert_eq!(out.len(), 2);
    assert!(String::from_utf8_lossy(&out[0]).contains("Stream timeout"));
    assert!(String::from_utf8_lossy(&out[1]).contains("message_stop"));
    assert!(relay.stats().failed);
}

#[test]
fn abort_before_message_start_emits_only_the_error() {
    let mut relay = AnthropicRelay::new("m");
    let out = relay.abort("api_error", "Stream error");
    assert_eq!(out.len(), 1);
    assert!(String::from_utf8_lossy(&out[0]).contains("\"type\":\"error\""));
}

// ═══════════════════════════════════════════════════════════════════════════════
// Non-streaming response contract
// ═══════════════════════════════════════════════════════════════════════════════

fn kitchen_sink_response() -> Value {
    json!({
        "id": "msg_01",
        "type": "message",
        "role": "assistant",
        "model": "vendor/model-1",
        "content": [
            {"type": "text", "text": "answer", "citations": [{"type": "web_search_result_location", "url": "https://example.com"}]},
            {"type": "thinking", "thinking": "plan", "signature": "sig"},
            {"type": "redacted_thinking", "data": "opaque"},
            {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": {"query": "x"}},
            {"type": "web_search_tool_result", "tool_use_id": "srvtoolu_1", "content": [{"type": "web_search_result", "url": "https://example.com", "title": "t"}]},
            {"type": "mcp_tool_result", "tool_use_id": "mcp_1", "is_error": false, "content": [{"type": "text", "text": "ok"}]},
            {"type": "future_block_2099", "whatever": {"nested": true}}
        ],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {
            "input_tokens": 100,
            "output_tokens": 20,
            "cache_creation_input_tokens": 10,
            "cache_read_input_tokens": 40,
            "cache_creation": {"ephemeral_5m_input_tokens": 10, "ephemeral_1h_input_tokens": 0},
            "server_tool_use": {"web_search_requests": 1},
            "service_tier": "standard",
            "speed": "fast",
            "inference_geo": "us"
        }
    })
}

#[test]
fn non_streaming_response_changes_only_the_model() {
    let original = kitchen_sink_response();
    let raw = serde_json::to_vec(&original).expect("response serializes");

    let (rewritten, usage) = rewrite_non_streaming_body(&raw, "claude-sonnet-4-6");
    let value: Value = serde_json::from_slice(&rewritten).expect("rewritten body is JSON");

    let mut expected = original;
    expected["model"] = json!("claude-sonnet-4-6");
    assert_eq!(value, expected, "server tools, citations, thinking and cache fields survive");
    assert_eq!(usage.input_tokens, 100);
    assert_eq!(usage.output_tokens, 20);
    assert_eq!(usage.cache_read_input_tokens, 40);
    assert_eq!(usage.web_search_requests, 1);
}

#[test]
fn non_streaming_invalid_json_is_unchanged() {
    let body = b"not json at all";
    let (rewritten, usage) = rewrite_non_streaming_body(body, "claude-sonnet-4-6");
    assert_eq!(rewritten, body);
    assert_eq!(usage, RelayUsage::default());
}

#[test]
fn non_streaming_body_without_model_is_byte_identical() {
    let body = br#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#;
    let (rewritten, _) = rewrite_non_streaming_body(body, "claude-sonnet-4-6");
    assert_eq!(rewritten, body);
}

// ═══════════════════════════════════════════════════════════════════════════════
// Retry policy and response headers
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn retry_policy_only_retries_transient_classes() {
    let retryable = ErrorClass::Retryable { base_delay_ms: 1000, max_retries: 3, reason: "test" };
    assert!(retry_delay(&retryable, 1).is_some());
    assert!(retry_delay(&retryable, 2).is_some());
    assert!(retry_delay(&retryable, 3).is_none(), "exhausted");

    assert!(retry_delay(&ErrorClass::Fixable { reason: "test" }, 1).is_none());
    assert!(retry_delay(&ErrorClass::Fatal { reason: "test" }, 1).is_none());
}

#[test]
fn relayable_header_allowlist_is_explicit() {
    for allowed in [
        "request-id",
        "x-request-id",
        "retry-after",
        "anthropic-ratelimit-requests-limit",
        "anthropic-ratelimit-tokens-remaining",
        "anthropic-ratelimit-input-tokens-reset",
    ] {
        assert!(is_relayable_header(allowed), "{allowed} should be relayed");
    }
    for rejected in [
        "content-length",
        "content-encoding",
        "transfer-encoding",
        "authorization",
        "x-api-key",
        "x-nexus-upstream-model",
    ] {
        assert!(!is_relayable_header(rejected), "{rejected} must not be relayed");
    }
}

#[test]
fn copy_upstream_headers_filters_the_hop() {
    let mut upstream = reqwest::header::HeaderMap::new();
    upstream.insert("request-id", "req_123".parse().unwrap());
    upstream.insert("anthropic-ratelimit-requests-remaining", "9".parse().unwrap());
    upstream.insert("content-length", "42".parse().unwrap());
    upstream.insert("content-encoding", "gzip".parse().unwrap());

    let mut out = HeaderMap::new();
    copy_upstream_headers(&upstream, &mut out);

    assert_eq!(out.get("request-id").unwrap(), "req_123");
    assert_eq!(out.get("anthropic-ratelimit-requests-remaining").unwrap(), "9");
    assert!(out.get("content-length").is_none());
    assert!(out.get("content-encoding").is_none());
}

#[test]
fn relayed_errors_keep_status_and_add_retry_hints() {
    let headers = reqwest::header::HeaderMap::new();

    let overloaded = relay_error_response(
        axum::http::StatusCode::from_u16(529).unwrap(),
        &headers,
        r#"{"type":"error","error":{"type":"overloaded_error","message":"Overloaded"}}"#
            .to_string(),
    );
    assert_eq!(overloaded.status(), 529);
    assert_eq!(overloaded.headers().get("x-should-retry").unwrap(), "true");
    assert_eq!(overloaded.headers().get("retry-after").unwrap(), "5");

    let rate_limited = relay_error_response(
        axum::http::StatusCode::from_u16(429).unwrap(),
        &headers,
        "{}".to_string(),
    );
    assert_eq!(rate_limited.headers().get("retry-after").unwrap(), "10");

    let invalid = relay_error_response(
        axum::http::StatusCode::BAD_REQUEST,
        &headers,
        r#"{"type":"error","error":{"type":"invalid_request_error","message":"bad"}}"#.to_string(),
    );
    assert_eq!(invalid.status(), 400);
    assert_eq!(invalid.headers().get("x-should-retry").unwrap(), "false");
    assert!(invalid.headers().get("retry-after").is_none());
}

// ═══════════════════════════════════════════════════════════════════════════════
// Handler-level contract (wiremock)
// ═══════════════════════════════════════════════════════════════════════════════

fn handler_config(base_url: String) -> crate::config::Config {
    let mut upstreams = std::collections::HashMap::new();
    upstreams.insert(
        "default".to_string(),
        crate::config::UpstreamConfig {
            base_url,
            api_key: Some("sk-ant-test".to_string()),
            upstream_type: Some(crate::config::UpstreamType::Anthropic),
        },
    );
    crate::config::Config {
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
        upstreams,
        model_map: Default::default(),
        max_concurrent_per_model: 5,
        permit_timeout_secs: 180,
        max_queue_depth: 20,
        // The global type is deliberately NIM: the per-upstream override is what
        // selects the passthrough.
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
        edit_rescue_enabled: false,
        cors_allowed_origins: Vec::new(),
    }
}

fn semaphores() -> ModelSemaphores {
    Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()))
}

fn original_request(stream: bool) -> anthropic::AnthropicRequest {
    serde_json::from_value(json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1024,
        "stream": stream
    }))
    .expect("valid Anthropic request")
}

#[tokio::test]
async fn non_streaming_handler_speaks_native_messages() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(kitchen_sink_response()))
        .mount(&server)
        .await;

    let raw = serde_json::to_vec(&kitchen_sink_request()).expect("request serializes");
    let original = original_request(false);
    let response = handle_anthropic_passthrough(
        Arc::new(handler_config(server.uri())),
        reqwest::Client::new(),
        &raw,
        &original,
        "vendor/model-1",
        "default",
        semaphores(),
        ClientHeaders::from_headers(&HeaderMap::new()),
    )
    .await
    .expect("native 200 must produce a response");

    assert_eq!(response.status(), 200);
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
    let value: Value = serde_json::from_slice(&body).expect("JSON body");
    assert_eq!(value["model"], "claude-sonnet-4-6", "model identity is preserved");
    assert!(value["content"].as_array().unwrap().iter().any(|b| b["type"] == "server_tool_use"));

    let received = server.received_requests().await.expect("recorded requests");
    assert_eq!(received.len(), 1);
    let sent = &received[0];
    assert_eq!(sent.url.path(), "/v1/messages");
    let sent_body: Value = serde_json::from_slice(&sent.body).expect("sent JSON");
    assert_eq!(sent_body["model"], "vendor/model-1");
    assert_eq!(sent_body["messages"][0]["content"][0]["cache_control"]["type"], "ephemeral");
    assert_eq!(sent_body["thinking"]["budget_tokens"], 1024);
    assert_eq!(sent_body["context_management"]["edits"][0]["type"], "clear_tool_uses_20250919");
    assert_eq!(sent_body["tools"][1]["type"], "web_search_20250305");
    assert_eq!(sent.headers.get("x-api-key").unwrap(), "sk-ant-test");
    assert!(sent.headers.get("authorization").is_none());
    assert!(sent.headers.get("anthropic-version").is_some());
    assert!(sent.headers.get("anthropic-beta").is_some());
}

#[tokio::test]
async fn streaming_handler_relays_native_sse() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let transcript = concat!(
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_01\",\"type\":\"message\",\"role\":\"assistant\",\"model\":\"vendor/model-1\",\"content\":[],\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":100,\"output_tokens\":1}}}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"thinking\",\"thinking\":\"\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"thinking_delta\",\"thinking\":\"plan\"}}\n\n",
        "event: content_block_delta\ndata: {\"type\":\"content_block_delta\",\"index\":0,\"delta\":{\"type\":\"signature_delta\",\"signature\":\"opaque-sig\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":0}\n\n",
        "event: content_block_start\ndata: {\"type\":\"content_block_start\",\"index\":1,\"content_block\":{\"type\":\"server_tool_use\",\"id\":\"srvtoolu_1\",\"name\":\"web_search\"}}\n\n",
        "event: content_block_stop\ndata: {\"type\":\"content_block_stop\",\"index\":1}\n\n",
        "event: message_delta\ndata: {\"type\":\"message_delta\",\"delta\":{\"stop_reason\":\"end_turn\",\"stop_sequence\":null},\"usage\":{\"output_tokens\":9}}\n\n",
        "event: message_stop\ndata: {\"type\":\"message_stop\"}\n\n",
    );

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("request-id", "req_abc")
                .set_body_string(transcript),
        )
        .mount(&server)
        .await;

    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1024,
        "stream": true
    }))
    .expect("request serializes");
    let original = original_request(true);

    let response = handle_anthropic_passthrough(
        Arc::new(handler_config(server.uri())),
        reqwest::Client::new(),
        &raw,
        &original,
        "vendor/model-1",
        "default",
        semaphores(),
        ClientHeaders::from_headers(&HeaderMap::new()),
    )
    .await
    .expect("native 200 must produce a stream");

    assert_eq!(response.status(), 200);
    assert_eq!(response.headers().get("content-type").unwrap(), "text/event-stream");
    assert_eq!(response.headers().get("request-id").unwrap(), "req_abc");
    assert_eq!(response.headers().get("x-nexus-upstream-model").unwrap(), "vendor/model-1");

    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
    let text = String::from_utf8(body.to_vec()).expect("UTF-8 SSE");
    for expected in [
        "event: message_start",
        "thinking_delta",
        "signature_delta",
        "server_tool_use",
        "event: message_delta",
        "event: message_stop",
    ] {
        assert!(text.contains(expected), "missing {expected:?} in relayed stream: {text}");
    }
    assert!(text.contains("\"model\":\"claude-sonnet-4-6\""), "{text}");
    assert!(!text.contains("vendor/model-1"), "the upstream model id must never leak: {text}");
}

#[tokio::test]
async fn native_error_is_relayed_with_its_status() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": {"type": "invalid_request_error", "message": "messages: field required"}
        })))
        .mount(&server)
        .await;

    let raw = serde_json::to_vec(&json!({
        "model": "claude-sonnet-4-6",
        "messages": [{"role": "user", "content": "hi"}],
        "max_tokens": 1024
    }))
    .expect("request serializes");
    let original = original_request(false);

    let response = handle_anthropic_passthrough(
        Arc::new(handler_config(server.uri())),
        reqwest::Client::new(),
        &raw,
        &original,
        "vendor/model-1",
        "default",
        semaphores(),
        ClientHeaders::from_headers(&HeaderMap::new()),
    )
    .await
    .expect("a native error is a relayed response, not a ProxyError");

    assert_eq!(response.status(), 400);
    assert_eq!(response.headers().get("x-should-retry").unwrap(), "false");
    let body = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
    let value: Value = serde_json::from_slice(&body).expect("native error JSON");
    assert_eq!(value["error"]["type"], "invalid_request_error");
    assert_eq!(value["error"]["message"], "messages: field required");
}
