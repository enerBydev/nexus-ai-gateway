//! COR-07 contract tests: every provider must satisfy the same invariants.

use std::sync::Arc;

use crate::config::{Config, ThinkingMechanism, UpstreamType};
use crate::ir::{IrMessage, IrMessageContent, IrRequest, IrRole};
use crate::provider::anthropic::AnthropicPassthroughProvider;
use crate::provider::openai_compat::OpenAiCompatProvider;
use crate::provider::router::AttemptHeaders;
use crate::provider::*;
use crate::reasoning::activation::EffortPolicy;

fn openai_provider(upstream_type: UpstreamType) -> Arc<dyn UpstreamProvider> {
    Arc::new(OpenAiCompatProvider::new(
        "default",
        "http://nim.example.com/",
        upstream_type,
        reqwest::Client::new(),
    ))
}

fn anthropic_provider() -> Arc<dyn UpstreamProvider> {
    Arc::new(AnthropicPassthroughProvider::new("native", "http://anthropic.example.com/"))
}

fn sample_ir() -> IrRequest {
    IrRequest {
        model: "claude-sonnet-4-6".to_string(),
        messages: vec![IrMessage {
            role: IrRole::User,
            content: IrMessageContent::Text("hola".to_string()),
            extra: serde_json::Value::Null,
        }],
        max_tokens: 1024,
        system: None,
        temperature: None,
        top_p: None,
        top_k: None,
        stop_sequences: None,
        stream: Some(true),
        tools: None,
        metadata: None,
        extra: serde_json::Value::Null,
    }
}

fn sample_request(upstream: &str, model: &str) -> CanonicalRequest {
    CanonicalRequest {
        ir: sample_ir(),
        target: TargetKey::new(upstream, model),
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
// Identity and endpoint
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn provider_ids_are_distinct() {
    assert_eq!(openai_provider(UpstreamType::NIM).id(), "openai_compat");
    assert_eq!(anthropic_provider().id(), "anthropic");
}

#[test]
fn endpoint_joins_base_url_without_double_slash() {
    // The base has a trailing slash on purpose.
    let openai = openai_provider(UpstreamType::NIM);
    assert_eq!(openai.endpoint(), "http://nim.example.com/v1/chat/completions");
    let anthropic = anthropic_provider();
    assert_eq!(anthropic.endpoint(), "http://anthropic.example.com/v1/messages");
}

// ═══════════════════════════════════════════════════════════════════════════════
// Auth
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn bearer_dialect_uses_authorization_and_no_anthropic_headers() {
    let provider = openai_provider(UpstreamType::NIM);
    let headers = provider
        .auth(&Credentials::new(Some("sk-secret")).with_anthropic_headers(Some("beta"), Some("v")));
    assert_eq!(headers["authorization"], "Bearer sk-secret");
    assert!(!headers.contains_key("x-api-key"));
    assert!(!headers.contains_key("anthropic-beta"));
    assert!(!headers.contains_key("anthropic-version"));
}

#[test]
fn anthropic_dialect_uses_x_api_key_and_version() {
    let provider = anthropic_provider();
    let headers = provider.auth(&Credentials::new(Some("sk-ant")));
    assert_eq!(headers["x-api-key"], "sk-ant");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    // Proxy minimum beta is always injected for this dialect.
    assert!(headers["anthropic-beta"]
        .to_str()
        .expect("header")
        .contains("prompt-caching-scope-2026-01-05"));
    assert!(!headers.contains_key("authorization"), "Anthropic never gets a bearer token");
}

#[test]
fn missing_key_emits_no_auth_header() {
    for provider in [openai_provider(UpstreamType::NIM), anthropic_provider()] {
        let headers = provider.auth(&Credentials::new(None));
        assert!(!headers.contains_key("authorization"), "{}", provider.id());
        assert!(!headers.contains_key("x-api-key"), "{}", provider.id());
    }
}

#[test]
fn credentials_debug_redacts_the_key() {
    let credentials = Credentials::new(Some("sk-must-not-leak"));
    let rendered = format!("{credentials:?}");
    assert!(!rendered.contains("sk-must-not-leak"));
    assert!(rendered.contains("redacted"));
}

// ═══════════════════════════════════════════════════════════════════════════════
// Capabilities (COR-24 + COR-09)
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn capabilities_are_provider_scoped() {
    let model = "nvidia/nemotron-3-ultra-550b-a55b";
    let nim = openai_provider(UpstreamType::NIM).capabilities(model);
    assert_eq!(nim.model.context_window, Some(1_000_000));
    assert_eq!(nim.model.verification, crate::capabilities::Verification::Unverified);
    assert_eq!(nim.effort_levels, &["none", "medium", "high"]);
    assert_eq!(nim.dialect, Dialect::OpenAiChat);
    assert_eq!(nim.auth, AuthStyle::Bearer);

    // Same model id, different provider: the COR-24 registry is keyed by
    // (provider, model), so no NIM number is copied onto the Anthropic dialect.
    let anthropic = anthropic_provider().capabilities(model);
    assert_eq!(anthropic.model.context_window, None);
    assert_eq!(anthropic.dialect, Dialect::AnthropicMessages);
    assert_eq!(anthropic.auth, AuthStyle::AnthropicKey);
}

#[test]
fn unknown_model_capabilities_stay_unknown() {
    let caps = openai_provider(UpstreamType::OpenAI).capabilities("vendor/unknown");
    assert_eq!(caps.model.context_window, None);
    assert_eq!(caps.model.max_output_tokens, None);
    assert_eq!(caps.model.pricing, None);
    assert!(caps.effort_levels.is_empty());
}

// ═══════════════════════════════════════════════════════════════════════════════
// Error classification
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn shared_statuses_classify_identically_across_dialects() {
    for provider in [openai_provider(UpstreamType::NIM), anthropic_provider()] {
        assert!(
            matches!(
                provider.classify_error(429, "{}"),
                crate::proxy::classify::ErrorClass::Retryable { .. }
            ),
            "429 must be retryable for {}",
            provider.id()
        );
        assert!(matches!(
            provider.classify_error(500, "{}"),
            crate::proxy::classify::ErrorClass::Retryable { .. }
        ));
        assert!(matches!(
            provider.classify_error(401, "{}"),
            crate::proxy::classify::ErrorClass::Fatal { .. }
        ));
    }
}

#[test]
fn structured_overflow_body_is_fixable() {
    let body = serde_json::json!({
        "error": {
            "message": "You passed 1000 input tokens and requested 500 output tokens. \
                        However, the model's context length is only 2000 tokens",
            "type": "BadRequestError",
            "param": "input_tokens"
        }
    })
    .to_string();
    let class = openai_provider(UpstreamType::NIM).classify_error(400, &body);
    assert!(matches!(class, crate::proxy::classify::ErrorClass::Fixable { .. }));
}

// ═══════════════════════════════════════════════════════════════════════════════
// Stub contract
// ═══════════════════════════════════════════════════════════════════════════════

#[tokio::test]
async fn anthropic_stub_payload_paths_are_typed_unsupported() {
    let provider = anthropic_provider();
    let request = sample_request("native", "claude-opus-4-6");
    let credentials = Credentials::new(Some("sk-ant"));

    let encode = provider.encode(&request).expect_err("stub cannot encode");
    assert!(matches!(encode, ProviderError::Unsupported(_)), "{encode:?}");

    let send = provider.send(&request, &credentials).await.expect_err("stub cannot send");
    assert!(matches!(send, ProviderError::Unsupported(_)), "{send:?}");
}

#[tokio::test]
async fn anthropic_stub_decode_reports_one_typed_error() {
    use futures::StreamExt;

    let provider = anthropic_provider();
    let response = UpstreamResponse {
        status: 200,
        headers: axum::http::HeaderMap::new(),
        body: UpstreamBody::Buffered(bytes::Bytes::from_static(b"{}")),
    };
    let events: Vec<_> = provider.decode_stream(response).collect().await;
    assert_eq!(events.len(), 1);
    assert!(matches!(events[0], Err(ProviderError::Unsupported(_))));
}

// ═══════════════════════════════════════════════════════════════════════════════
// Registry (COR-17)
// ═══════════════════════════════════════════════════════════════════════════════

fn registry_config() -> Config {
    let mut config = Config::minimal_for_tests();
    config.upstreams.insert(
        "default".into(),
        crate::config::UpstreamConfig {
            base_url: "http://default:8315".into(),
            api_key: Some("default-key".into()),
            upstream_type: None,
        },
    );
    config.upstreams.insert(
        "native".into(),
        crate::config::UpstreamConfig {
            base_url: "http://anthropic:9000".into(),
            api_key: Some("anthropic-key".into()),
            upstream_type: Some(UpstreamType::Anthropic),
        },
    );
    config.upstreams.insert(
        "cf".into(),
        crate::config::UpstreamConfig {
            base_url: "http://cf:8080".into(),
            api_key: None,
            upstream_type: Some(UpstreamType::OpenAI),
        },
    );
    config
}

#[test]
fn registry_builds_one_provider_per_upstream_by_type() {
    let registry = ProviderRegistry::from_config(&registry_config(), reqwest::Client::new());
    assert_eq!(registry.get("default").expect("default").id(), "openai_compat");
    assert_eq!(registry.get("native").expect("native").id(), "anthropic");
    assert_eq!(registry.get("cf").expect("cf").id(), "openai_compat");
    assert_eq!(registry.get("cf").expect("cf").endpoint(), "http://cf:8080/v1/chat/completions");
}

#[test]
fn registry_falls_back_to_default_for_unknown_names() {
    let registry = ProviderRegistry::from_config(&registry_config(), reqwest::Client::new());
    assert_eq!(registry.get("missing").expect("default fallback").id(), "openai_compat");
}

// ═══════════════════════════════════════════════════════════════════════════════
// Headers
// ═══════════════════════════════════════════════════════════════════════════════

#[test]
fn attempt_headers_expose_the_served_target() {
    let mut headers = axum::http::HeaderMap::new();
    let attempt = AttemptHeaders {
        target: TargetKey::new("bigmodel", "glm-5"),
        fallback_count: 2,
        effort_effective: Some("high".to_string()),
    };
    attempt.insert(&mut headers);
    assert_eq!(headers["x-nexus-target"], "bigmodel");
    assert_eq!(headers["x-nexus-upstream-model"], "glm-5");
    assert_eq!(headers["x-nexus-fallback-count"], "2");
    assert_eq!(headers["x-nexus-effort-effective"], "high");
}

#[test]
fn attempt_headers_skip_unrepresentable_values_and_absent_effort() {
    let mut headers = axum::http::HeaderMap::new();
    AttemptHeaders {
        target: TargetKey::new("default", "bad\nmodel"),
        fallback_count: 0,
        effort_effective: None,
    }
    .insert(&mut headers);
    assert_eq!(headers["x-nexus-target"], "default");
    assert!(!headers.contains_key("x-nexus-upstream-model"));
    assert_eq!(headers["x-nexus-fallback-count"], "0");
    assert!(!headers.contains_key("x-nexus-effort-effective"));
}
