//! OpenAI-compatible provider: IR lowering and canonical stream decoding.

use bytes::Bytes;
use futures::StreamExt;

use crate::config::ThinkingMechanism;
use crate::ir::{
    IrContent, IrMessage, IrMessageContent, IrRequest, IrRole, IrSystem, IrSystemBlock,
};
use crate::provider::openai_compat::OpenAiCompatProvider;
use crate::provider::{
    CanonicalBlock, CanonicalDelta, CanonicalEvent, CanonicalRequest, Credentials, ProviderError,
    TargetKey, ThinkingRequest, UpstreamBody, UpstreamProvider, UpstreamResponse,
};
use crate::reasoning::activation::EffortPolicy;

fn provider() -> OpenAiCompatProvider {
    OpenAiCompatProvider::new(
        "default",
        "http://nim.example.com/",
        crate::config::UpstreamType::NIM,
        reqwest::Client::new(),
    )
}

fn ir_with(content: IrMessageContent) -> IrRequest {
    IrRequest {
        model: "claude-sonnet-4-6".to_string(),
        messages: vec![IrMessage { role: IrRole::User, content, extra: serde_json::Value::Null }],
        max_tokens: 1024,
        system: None,
        temperature: Some(0.2),
        top_p: None,
        top_k: None,
        stop_sequences: None,
        stream: Some(true),
        tools: None,
        metadata: None,
        extra: serde_json::Value::Null,
    }
}

fn request(ir: IrRequest, model: &str) -> CanonicalRequest {
    CanonicalRequest {
        ir,
        target: TargetKey::new("default", model),
        stream: true,
        thinking: ThinkingRequest {
            mechanism: ThinkingMechanism::ChatTemplate,
            policy: EffortPolicy::MaxSupported,
            client_effort: None,
            client_thinking: None,
            budget_tokens: None,
        },
        max_output_tokens: None,
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// encode
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn encode_lowers_a_text_request() {
    let payload = provider()
        .encode(&request(ir_with(IrMessageContent::Text("hola".to_string())), "vendor/model"))
        .expect("simple request encodes");
    let body = &payload.body;
    assert_eq!(body["model"], "vendor/model");
    assert_eq!(body["messages"][0]["role"], "user");
    assert_eq!(body["messages"][0]["content"], "hola");
    assert_eq!(body["max_tokens"], 1024);
    // temperature is f32 on the wire: compare numerically, not by JSON text.
    let temperature = body["temperature"].as_f64().expect("temperature");
    assert!((temperature - 0.2).abs() < 1e-6, "unexpected temperature {temperature}");
    assert_eq!(body["stream"], true);
    assert_eq!(body["stream_options"]["include_usage"], true);
    assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
    assert!(payload.losses.is_empty());
}

#[test]
fn encode_consolidates_system_blocks_into_one_message() {
    let mut ir = ir_with(IrMessageContent::Text("hola".to_string()));
    ir.system = Some(IrSystem::Blocks(vec![
        IrSystemBlock {
            block_type: "text".to_string(),
            text: "first".to_string(),
            cache_control: None,
        },
        IrSystemBlock {
            block_type: "text".to_string(),
            text: "second".to_string(),
            cache_control: None,
        },
    ]));
    let payload = provider().encode(&request(ir, "m")).expect("encodes");
    assert_eq!(payload.body["messages"][0]["role"], "system");
    assert_eq!(payload.body["messages"][0]["content"], "first\n\nsecond");
    assert_eq!(payload.body["messages"][1]["role"], "user");
}

#[test]
fn encode_selects_effort_from_the_cor09_registry() {
    let payload = provider()
        .encode(&request(
            ir_with(IrMessageContent::Text("hola".to_string())),
            "nvidia/nemotron-3-ultra-550b-a55b",
        ))
        .expect("encodes");
    assert_eq!(payload.body["reasoning_effort"], "high");

    // Unknown target: no effort field is invented.
    let payload = provider()
        .encode(&request(ir_with(IrMessageContent::Text("hola".to_string())), "unknown/model"))
        .expect("encodes");
    assert!(payload.body.get("reasoning_effort").is_none());
}

#[test]
fn encode_keeps_no_thinking_kwargs_for_other_mechanisms() {
    let mut req = request(ir_with(IrMessageContent::Text("hola".to_string())), "m");
    req.thinking.mechanism = ThinkingMechanism::None;
    let payload = provider().encode(&req).expect("encodes");
    assert!(payload.body.get("chat_template_kwargs").is_none());
}

#[test]
fn encode_uses_the_precheck_output_cap() {
    let mut req = request(ir_with(IrMessageContent::Text("hola".to_string())), "m");
    req.max_output_tokens = Some(512);
    let payload = provider().encode(&req).expect("encodes");
    assert_eq!(payload.body["max_tokens"], 512);
}

#[test]
fn encode_rejects_blocks_outside_the_skeleton_subset() {
    let ir = ir_with(IrMessageContent::Blocks(vec![IrContent::ToolUse {
        id: "toolu_1".to_string(),
        name: "secret_tool".to_string(),
        input: serde_json::json!({"secret": "must-not-appear"}),
    }]));
    let error = provider().encode(&request(ir, "m")).expect_err("tool_use is not encoded yet");
    let message = error.to_string();
    assert!(message.contains("tool_use"), "{message}");
    assert!(!message.contains("secret"), "error must not leak tool input: {message}");
}

// ═══════════════════════════════════════════════════════════════════════════════
// decode
// ═══════════════════════════════════════════════════════════════════════════════

fn buffered(body: &str) -> UpstreamResponse {
    UpstreamResponse {
        status: 200,
        headers: axum::http::HeaderMap::new(),
        body: UpstreamBody::Buffered(Bytes::from(body.to_string())),
    }
}

#[tokio::test]
async fn decode_buffered_response_emits_canonical_events() {
    let body = serde_json::json!({
        "id": "x", "object": "chat.completion", "created": 1, "model": "m",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "reasoning_content": "think",
                "content": "hi",
                "tool_calls": [{
                    "id": "t1", "type": "function",
                    "function": {"name": "f", "arguments": "{}"}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": {"prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15}
    })
    .to_string();

    let events: Vec<_> = provider().decode_stream(buffered(&body)).collect().await;
    let events: Vec<CanonicalEvent> = events.into_iter().map(|e| e.expect("event")).collect();

    assert!(matches!(events[0], CanonicalEvent::MessageStart { .. }));
    assert!(events.contains(&CanonicalEvent::BlockStart { index: 1, block: CanonicalBlock::Text }));
    assert!(events.contains(&CanonicalEvent::BlockDelta {
        index: 1,
        delta: CanonicalDelta::Text("hi".to_string())
    }));
    assert!(events.contains(&CanonicalEvent::BlockStart {
        index: 2,
        block: CanonicalBlock::ToolUse { id: "t1".to_string(), name: "f".to_string() }
    }));
    assert!(matches!(
        events[events.len() - 2],
        CanonicalEvent::MessageDelta { ref stop_reason, ref usage }
            if stop_reason.as_deref() == Some("tool_calls") && usage.input_tokens == 10
    ));
    assert_eq!(events.last(), Some(&CanonicalEvent::MessageStop));
}

fn sse_response(chunks: Vec<&'static str>) -> UpstreamResponse {
    let chunks: Vec<Result<Bytes, reqwest::Error>> =
        chunks.into_iter().map(|chunk| Ok(Bytes::from_static(chunk.as_bytes()))).collect();
    UpstreamResponse {
        status: 200,
        headers: axum::http::HeaderMap::new(),
        body: UpstreamBody::Streaming(futures::stream::iter(chunks).boxed()),
    }
}

#[tokio::test]
async fn decode_sse_handles_split_events_and_terminal_usage() {
    // The second event is split across two network chunks on purpose.
    let response = sse_response(vec![
        "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"He\"}}]}\n\n",
        "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"llo\"},\"finish_reason\":\"stop\"}],\"usage\":{\"prompt_tokens\":3,\"completion_tokens\":2,\"total_tokens\":5}}\n\n",
        "data: [DONE]\n\n",
    ]);
    let events: Vec<_> = provider()
        .decode_stream(response)
        .collect::<Vec<Result<CanonicalEvent, ProviderError>>>()
        .await;

    let text: String = events
        .iter()
        .filter_map(|event| match event {
            Ok(CanonicalEvent::BlockDelta { delta: CanonicalDelta::Text(text), .. }) => {
                Some(text.as_str())
            }
            _ => None,
        })
        .collect();
    assert_eq!(text, "Hello");

    let delta = events
        .iter()
        .find_map(|event| match event {
            Ok(CanonicalEvent::MessageDelta { stop_reason, usage }) => {
                Some((stop_reason.clone(), usage.clone()))
            }
            _ => None,
        })
        .expect("message_delta");
    assert_eq!(delta.0.as_deref(), Some("stop"));
    assert_eq!(delta.1.output_tokens, 2);

    // Exactly one MessageStop, and it is the terminal event.
    assert_eq!(
        events.iter().filter(|event| matches!(event, Ok(CanonicalEvent::MessageStop))).count(),
        1
    );
    assert!(matches!(events.last(), Some(Ok(CanonicalEvent::MessageStop))));
}

#[tokio::test]
async fn decode_sse_truncated_stream_still_terminates() {
    let response = sse_response(vec![
        "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"created\":1,\"model\":\"m\",\"choices\":[{\"index\":0,\"delta\":{\"content\":\"partial\"}}]}\n\n",
        // No [DONE], no finish_reason: the upstream connection died.
    ]);
    let events: Vec<_> = provider().decode_stream(response).collect().await;
    assert!(matches!(events.last(), Some(Ok(CanonicalEvent::MessageStop))));
}

#[tokio::test]
async fn decode_sse_malformed_chunk_is_a_typed_error() {
    let response = sse_response(vec!["data: {not json}\n\n"]);
    let events: Vec<_> = provider().decode_stream(response).collect().await;
    assert!(matches!(events[0], Err(ProviderError::Decode(_))), "{:?}", events[0]);
}

// ═══════════════════════════════════════════════════════════════════════════════
// send (one attempt, no retry)
// ═══════════════════════════════════════════════════════════════════════════════

fn non_streaming_request() -> CanonicalRequest {
    let mut req = request(ir_with(IrMessageContent::Text("hola".to_string())), "vendor/model");
    req.stream = false;
    req.ir.stream = Some(false);
    req
}

#[tokio::test]
async fn send_performs_one_attempt_and_buffers_non_streaming() {
    use wiremock::matchers::{header, method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .and(header("authorization", "Bearer sk-test"))
        .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
            "id": "x", "object": "chat.completion", "created": 1, "model": "vendor/model",
            "choices": [{"index": 0, "message": {"role": "assistant", "content": "ok"}, "finish_reason": "stop"}]
        })))
        .expect(1)
        .mount(&server)
        .await;

    let provider = OpenAiCompatProvider::new(
        "default",
        &server.uri(),
        crate::config::UpstreamType::NIM,
        reqwest::Client::new(),
    );
    let response = provider
        .send(&non_streaming_request(), &Credentials::new(Some("sk-test")))
        .await
        .expect("one attempt succeeds");
    assert_eq!(response.status, 200);
    assert!(matches!(response.body, UpstreamBody::Buffered(_)));
}

#[tokio::test]
async fn send_returns_http_errors_as_ok_for_the_router_to_classify() {
    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    let server = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(503).set_body_string("overloaded"))
        .mount(&server)
        .await;

    let provider = OpenAiCompatProvider::new(
        "default",
        &server.uri(),
        crate::config::UpstreamType::NIM,
        reqwest::Client::new(),
    );
    let response = provider
        .send(&non_streaming_request(), &Credentials::new(None))
        .await
        .expect("an HTTP error response is not a transport error");
    assert_eq!(response.status, 503);
}
