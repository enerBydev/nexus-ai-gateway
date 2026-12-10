//! COR-07 convergence: end-to-end wiring tests against the real binary.
//!
//! These tests exist to prove that the three merged fronts are *connected*, not
//! just present:
//!
//! - the Anthropic dialect takes the native `/v1/messages` passthrough
//!   (`x-api-key`, original body, native SSE relayed, model identity restored),
//! - the OpenAI-compatible dialects keep the adapter path (NIM with its thinking
//!   hints, plain OpenAI without them) and the translated Anthropic answer,
//! - the router's attempt headers (`x-nexus-target`, `x-nexus-fallback-count`)
//!   are emitted by both paths,
//! - the COR-16 body limit still guards the passthrough after the extractor
//!   changed from `Json` to `Bytes`,
//! - a truncated native stream is closed locally (COR-04 behaviour preserved).
//!
//! No real credentials: every upstream is a wiremock server and the child
//! process gets `env_clear()` plus throwaway HOME/XDG directories.
#![cfg(unix)]

use std::collections::HashMap;
use std::fs;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

use serde_json::{json, Value};
use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const CLIENT_MODEL: &str = "claude-opus-4-6";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_nexus-ai-gateway")
}

fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("ephemeral port");
    listener.local_addr().expect("local addr").port()
}

fn temp_root() -> PathBuf {
    let base = PathBuf::from("/tmp/opencode");
    if base.is_dir() {
        base
    } else {
        std::env::temp_dir()
    }
}

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = temp_root().join(format!("nig-cor07-{label}-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

/// The complete config file. `extra` carries per-test routes and upstreams.
fn render(upstream: &str, global_type: &str, extra: &str, ports: (u16, u16)) -> String {
    format!(
        "UPSTREAM_BASE_URL={upstream}\n\
         UPSTREAM_API_KEY=test-key\n\
         NEXUS_UPSTREAM_TYPE={global_type}\n\
         BIND_ADDR=127.0.0.1\n\
         ADMIN_BIND_ADDR=127.0.0.1\n\
         PORT={}\n\
         ADMIN_PORT={}\n\
         DISABLE_HEALTH_CHECK=true\n\
         TELEMETRY_ENABLED=false\n\
         WEB_FETCH_ENABLED=false\n\
         CB_ENABLED=false\n\
         {extra}",
        ports.0, ports.1
    )
}

struct Gateway {
    child: Child,
    root: PathBuf,
    port: u16,
    log_path: PathBuf,
}

impl Gateway {
    async fn start(upstream: &str, global_type: &str, extra: &str) -> Self {
        let root = temp_dir("gw");
        for part in ["home", "state", "runtime", "data", "cache"] {
            fs::create_dir_all(root.join(part)).expect("xdg dir");
        }
        let port = free_port();
        let admin_port = loop {
            let candidate = free_port();
            if candidate != port {
                break candidate;
            }
        };
        let config_path = root.join("gateway.env");
        let log_path = root.join("gateway.log");
        fs::write(&config_path, render(upstream, global_type, extra, (port, admin_port)))
            .expect("write config");

        let log = fs::File::create(&log_path).expect("log file");
        let child = Command::new(bin())
            .arg("--config")
            .arg(&config_path)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("PATH", "/usr/bin:/bin")
            .env("RUST_LOG", "nexus_ai_gateway=debug")
            .stdout(Stdio::from(log.try_clone().expect("clone log")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn gateway");
        let gateway = Self { child, root, port, log_path };
        gateway.wait_healthy().await;
        gateway
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    async fn wait_healthy(&self) {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(resp) = client
                .get(format!("http://127.0.0.1:{}/health", self.port))
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("gateway never became healthy\n--- log ---\n{}", self.log());
    }

    async fn post_messages(&self, body: Value) -> (u16, HashMap<String, String>, String) {
        let response = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/v1/messages", self.port))
            .header("content-type", "application/json")
            .header("anthropic-version", "2023-06-01")
            .header("anthropic-beta", "interleaved-thinking-2025-05-14")
            .json(&body)
            .send()
            .await
            .expect("request reaches the gateway");
        let status = response.status().as_u16();
        let mut headers = HashMap::new();
        for name in [
            "x-nexus-target",
            "x-nexus-upstream-model",
            "x-nexus-fallback-count",
            "x-nexus-context-limit",
            "x-nexus-context-source",
            "x-nexus-cc-context-window",
            "content-type",
        ] {
            let value = response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<absent>")
                .to_string();
            headers.insert(name.to_string(), value);
        }
        let body = response.text().await.unwrap_or_default();
        (status, headers, body)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if self.child.try_wait().ok().flatten().is_none() {
            let _ = Command::new("kill").args(["-TERM", &self.child.id().to_string()]).status();
            let deadline = Instant::now() + Duration::from_secs(5);
            while Instant::now() < deadline {
                if self.child.try_wait().ok().flatten().is_some() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(50));
            }
            let _ = self.child.kill();
            let _ = self.child.wait();
        }
        let _ = fs::remove_dir_all(&self.root);
    }
}

fn user_request(stream: bool, content: &str) -> Value {
    json!({
        "model": CLIENT_MODEL,
        "max_tokens": 64,
        "stream": stream,
        "messages": [{ "role": "user", "content": content }],
    })
}

fn chat_completion_body() -> Value {
    json!({
        "id": "chatcmpl-1",
        "object": "chat.completion",
        "created": 0,
        "model": "mock-upstream-model",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "Hello from chat" },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
    })
}

fn native_sse() -> String {
    [
        r#"event: message_start
data: {"type":"message_start","message":{"id":"msg_native","type":"message","role":"assistant","model":"claude-upstream-model","content":[],"stop_reason":null,"stop_sequence":null,"usage":{"input_tokens":11,"output_tokens":1,"cache_creation_input_tokens":3,"cache_read_input_tokens":2}}}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":0,"content_block":{"type":"thinking","thinking":"","signature":""}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"thinking_delta","thinking":"hmm"}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":0,"delta":{"type":"signature_delta","signature":"native-sig"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":0}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":1,"content_block":{"type":"server_tool_use","id":"srvtoolu_1","name":"web_search"}}"#,
        r#"event: content_block_delta
data: {"type":"content_block_delta","index":1,"delta":{"type":"input_json_delta","partial_json":"{\"query\":\"x\"}"}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":1}"#,
        r#"event: content_block_start
data: {"type":"content_block_start","index":2,"content_block":{"type":"web_search_tool_result","tool_use_id":"srvtoolu_1","content":[{"type":"web_search_result","url":"https://e.example","title":"E"}]}}"#,
        r#"event: content_block_stop
data: {"type":"content_block_stop","index":2}"#,
        r#"event: message_delta
data: {"type":"message_delta","delta":{"stop_reason":"end_turn","stop_sequence":null},"usage":{"output_tokens":7}}"#,
        r#"event: message_stop
data: {"type":"message_stop"}"#,
    ]
    .join("\n\n")
        + "\n\n"
}

fn native_response() -> Value {
    json!({
        "id": "msg_native",
        "type": "message",
        "role": "assistant",
        "model": "claude-upstream-model",
        "content": [
            { "type": "thinking", "thinking": "hmm", "signature": "native-sig" },
            { "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_search", "input": { "query": "x" } },
            { "type": "web_search_tool_result", "tool_use_id": "srvtoolu_1",
              "content": [{ "type": "web_search_result", "url": "https://e.example", "title": "E" }] }
        ],
        "stop_reason": "end_turn",
        "stop_sequence": null,
        "usage": {
            "input_tokens": 11,
            "output_tokens": 7,
            "cache_creation_input_tokens": 3,
            "cache_read_input_tokens": 2
        }
    })
}

fn json_body(raw: &[u8]) -> Value {
    serde_json::from_slice(raw).expect("upstream request body is JSON")
}

// ═══════════════════════════════════════════════════════════════════════════════
// OpenAI-compatible adapter path (NIM and plain OpenAI)
// ═══════════════════════════════════════════════════════════════════════════════

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn nim_upstream_keeps_the_openai_adapter_path() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body()))
        .mount(&upstream)
        .await;

    let gateway =
        Gateway::start(&upstream.uri(), "nim", "MODEL_MAP_CLAUDE_OPUS_4_6=default:mock-model\n")
            .await;

    let (status, headers, body) = gateway.post_messages(user_request(false, "hi")).await;
    assert_eq!(status, 200, "{body}");
    let parsed: Value = serde_json::from_str(&body).expect("Anthropic JSON body");
    assert_eq!(parsed["type"], "message");
    assert_eq!(parsed["model"], CLIENT_MODEL, "model identity is preserved");
    assert_eq!(parsed["content"][0]["type"], "text");
    assert_eq!(parsed["content"][0]["text"], "Hello from chat");

    assert_eq!(headers["x-nexus-upstream-model"], "mock-model");
    assert_eq!(headers["x-nexus-target"], "default");
    assert_eq!(headers["x-nexus-fallback-count"], "0");
    assert_ne!(headers["x-nexus-context-limit"], "<absent>", "COR-24 headers");
    assert!(headers["content-type"].starts_with("application/json"), "{headers:?}");

    let requests = upstream.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].url.path(), "/v1/chat/completions");
    assert_eq!(
        requests[0].headers.get("authorization").and_then(|v| v.to_str().ok()),
        Some("Bearer test-key")
    );
    let sent = json_body(&requests[0].body);
    assert_eq!(sent["model"], "mock-model");
    assert!(sent.get("messages").is_some(), "OpenAI shape: {sent}");
    assert!(sent.get("chat_template_kwargs").is_some(), "NIM keeps its thinking hint: {sent}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn openai_upstream_gets_no_nim_specific_hints() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(chat_completion_body()))
        .mount(&upstream)
        .await;

    let gateway =
        Gateway::start(&upstream.uri(), "openai", "MODEL_MAP_CLAUDE_OPUS_4_6=default:gpt-test\n")
            .await;

    let (status, headers, body) = gateway.post_messages(user_request(false, "hi")).await;
    assert_eq!(status, 200, "{body}");
    let parsed: Value = serde_json::from_str(&body).expect("Anthropic JSON body");
    assert_eq!(parsed["content"][0]["text"], "Hello from chat");
    assert_eq!(headers["x-nexus-upstream-model"], "gpt-test");
    assert_eq!(headers["x-nexus-target"], "default");

    let requests = upstream.received_requests().await.expect("recorded");
    let sent = json_body(&requests[0].body);
    assert_eq!(sent["model"], "gpt-test");
    assert!(sent.get("chat_template_kwargs").is_none(), "no NIM hint for openai: {sent}");
    assert!(sent.get("thinking").is_none(), "no Anthropic thinking for openai: {sent}");
}

// ═══════════════════════════════════════════════════════════════════════════════
// Anthropic native passthrough
// ═══════════════════════════════════════════════════════════════════════════════

fn anthropic_route(upstream: &MockServer) -> String {
    format!(
        "UPSTREAM_BIGMODEL_BASE_URL={}\n\
         UPSTREAM_BIGMODEL_API_KEY=sk-ant-fake\n\
         UPSTREAM_BIGMODEL_TYPE=anthropic\n\
         MODEL_MAP_CLAUDE_OPUS_4_6=bigmodel:claude-upstream-model\n",
        upstream.uri()
    )
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_upstream_relays_native_sse_event_by_event() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .insert_header("request-id", "req_native_1")
                .set_body_string(native_sse()),
        )
        .mount(&upstream)
        .await;

    let gateway = Gateway::start(&upstream.uri(), "nim", &anthropic_route(&upstream)).await;

    let mut request = user_request(true, "hi");
    request["metadata"] = json!({ "user_id": "u-1" });
    request["tools"] = json!([{ "type": "web_search_20250305", "name": "web_search" }]);
    let (status, headers, body) = gateway.post_messages(request).await;
    assert_eq!(status, 200, "{body}");

    assert_eq!(headers["x-nexus-upstream-model"], "claude-upstream-model");
    assert_eq!(headers["x-nexus-target"], "bigmodel");
    assert!(headers["content-type"].starts_with("text/event-stream"), "{headers:?}");
    assert_ne!(headers["x-nexus-context-limit"], "<absent>", "COR-24 headers");

    // Every upstream event survives, in order, with its event name.
    for event in [
        "message_start",
        "content_block_start",
        "content_block_delta",
        "content_block_stop",
        "message_delta",
        "message_stop",
    ] {
        assert!(body.contains(&format!("event: {event}\n")), "missing {event}: {body}");
    }
    assert!(body.contains("\"type\":\"server_tool_use\""), "server tool relayed: {body}");
    assert!(body.contains("\"type\":\"signature_delta\""), "signature relayed: {body}");
    assert!(body.contains("\"type\":\"web_search_tool_result\""), "server result relayed: {body}");
    assert!(
        body.contains("\"model\":\"claude-opus-4-6\""),
        "message_start model is the client alias: {body}"
    );
    assert!(!body.contains("claude-upstream-model"), "upstream model never leaks: {body}");

    let requests = upstream.received_requests().await.expect("recorded");
    assert_eq!(requests.len(), 1, "no probing or extra calls on the native path");
    assert_eq!(requests[0].url.path(), "/v1/messages");
    assert_eq!(
        requests[0].headers.get("x-api-key").and_then(|v| v.to_str().ok()),
        Some("sk-ant-fake")
    );
    assert!(
        requests[0].headers.get("authorization").is_none(),
        "native auth is x-api-key, never Bearer"
    );
    assert_eq!(
        requests[0].headers.get("anthropic-version").and_then(|v| v.to_str().ok()),
        Some("2023-06-01")
    );
    let beta = requests[0]
        .headers
        .get("anthropic-beta")
        .and_then(|v| v.to_str().ok())
        .expect("beta header");
    assert!(beta.contains("interleaved-thinking-2025-05-14"), "{beta}");
    assert!(beta.contains("prompt-caching-scope-2026-01-05"), "{beta}");

    // The original body survives: only `model` is replaced.
    let sent = json_body(&requests[0].body);
    assert_eq!(sent["model"], "claude-upstream-model");
    assert_eq!(sent["metadata"]["user_id"], "u-1");
    assert_eq!(sent["tools"][0]["type"], "web_search_20250305");
    assert_eq!(sent["messages"][0]["content"], "hi");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_upstream_relays_native_non_streaming_body_verbatim() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(native_response()))
        .mount(&upstream)
        .await;

    let gateway = Gateway::start(&upstream.uri(), "nim", &anthropic_route(&upstream)).await;
    let (status, headers, body) = gateway.post_messages(user_request(false, "hi")).await;
    assert_eq!(status, 200, "{body}");

    let parsed: Value = serde_json::from_str(&body).expect("native JSON relayed");
    let mut expected = native_response();
    expected["model"] = json!(CLIENT_MODEL);
    assert_eq!(parsed, expected, "only the model id changes");
    assert_eq!(headers["x-nexus-upstream-model"], "claude-upstream-model");
    assert_eq!(headers["x-nexus-target"], "bigmodel");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn anthropic_native_error_envelope_is_relayed_with_its_status() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(400).set_body_json(json!({
            "type": "error",
            "error": { "type": "invalid_request_error", "message": "max_tokens: too large" }
        })))
        .mount(&upstream)
        .await;

    let gateway = Gateway::start(&upstream.uri(), "nim", &anthropic_route(&upstream)).await;
    let (status, _headers, body) = gateway.post_messages(user_request(false, "hi")).await;
    assert_eq!(status, 400, "{body}");
    let parsed: Value = serde_json::from_str(&body).expect("native error relayed");
    assert_eq!(parsed["error"]["type"], "invalid_request_error");
    assert_eq!(parsed["error"]["message"], "max_tokens: too large");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn truncated_native_stream_is_closed_locally() {
    let upstream = MockServer::start().await;
    let truncated = concat!(
        "event: message_start\n",
        "data: {\"type\":\"message_start\",\"message\":{\"id\":\"msg_t\",\"type\":\"message\",",
        "\"role\":\"assistant\",\"model\":\"claude-upstream-model\",\"content\":[],",
        "\"stop_reason\":null,\"stop_sequence\":null,\"usage\":{\"input_tokens\":1,\"output_tokens\":0}}}\n\n",
        "event: content_block_start\n",
        "data: {\"type\":\"content_block_start\",\"index\":0,\"content_block\":{\"type\":\"text\",\"text\":\"\"}}\n\n",
    );
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("content-type", "text/event-stream")
                .set_body_string(truncated),
        )
        .mount(&upstream)
        .await;

    let gateway = Gateway::start(&upstream.uri(), "nim", &anthropic_route(&upstream)).await;
    let (status, _headers, body) = gateway.post_messages(user_request(true, "hi")).await;
    assert_eq!(status, 200, "{body}");
    assert!(body.contains("event: error\n"), "truncation is reported: {body}");
    assert!(
        body.contains("event: message_stop\n"),
        "the message is closed so CC never hangs: {body}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn body_limit_still_guards_the_passthrough_path() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/messages"))
        .respond_with(ResponseTemplate::new(200).set_body_json(native_response()))
        .mount(&upstream)
        .await;

    let gateway = Gateway::start(
        &upstream.uri(),
        "nim",
        &format!("{}MAX_REQUEST_BODY_BYTES=1024\n", anthropic_route(&upstream)),
    )
    .await;

    let (status, _headers, body) =
        gateway.post_messages(user_request(false, &"x".repeat(2048))).await;
    assert_eq!(status, 413, "{body}");
    let parsed: Value = serde_json::from_str(&body).expect("Anthropic-shaped error");
    assert_eq!(parsed["type"], "error");
    assert_eq!(
        upstream.received_requests().await.expect("recorded").len(),
        0,
        "an oversized body never reaches the upstream"
    );
}
