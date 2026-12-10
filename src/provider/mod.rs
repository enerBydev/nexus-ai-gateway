//! COR-07: upstream provider abstraction.
//!
//! One trait, one canonical request, one canonical event stream. The proxy handler
//! resolves a Claude alias into an ordered list of targets, lowers the request into
//! [`CanonicalRequest`] and hands it to a provider; the provider owns everything that
//! is dialect-specific (endpoint, auth headers, wire encoding, stream decoding and
//! error classification) and nothing that is policy (ordering, permits, retries,
//! circuit breakers) — that lives in [`router`].
//!
//! The canonical payload is the COR-25 [`IrRequest`], so a provider never re-parses
//! Anthropic wire types: it lowers the IR to its own dialect. The Anthropic passthrough
//! is the identity lowering (`ir::round_trip_anthropic`), which is why the IR keeps
//! every request field.
//!
//! This module is a skeleton: the handler still uses the legacy `transform` +
//! `retry` path. See `design/COR-07-provider-trait.md` for the migration plan.

pub mod anthropic;
pub mod openai_compat;
pub mod router;

use std::fmt;
use std::future::Future;
use std::pin::Pin;

use axum::http::HeaderMap;
use bytes::Bytes;
use futures::stream::BoxStream;

use crate::capabilities::ModelCapabilities;
use crate::config::{Config, UpstreamType};
use crate::ir::{IrLoss, IrRequest, IrUsage};
use crate::proxy::classify::ErrorClass;
use crate::reasoning::activation::EffortPolicy;

// ═══════════════════════════════════════════════════════════════════════════════
// Identity
// ═══════════════════════════════════════════════════════════════════════════════

/// A concrete upstream endpoint plus the model it will serve.
///
/// This is the unit of routing, concurrency permits and circuit breaking. The
/// current handler keys permits and breakers by model id only, so two upstreams
/// serving the same id share both; [`TargetKey::permit_key`] gives the composite key
/// that fixes it without changing `concurrency.rs`.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TargetKey {
    /// Named upstream (`default`, `bigmodel`, ...), from the COR-17 registry.
    pub upstream: String,
    /// Model id as sent on the wire to that upstream.
    pub model: String,
}

impl TargetKey {
    pub fn new(upstream: impl Into<String>, model: impl Into<String>) -> Self {
        Self { upstream: upstream.into(), model: model.into() }
    }

    /// Key for per-upstream+model semaphores and circuit breakers.
    ///
    /// `model` may itself contain `:`, so this string is a label/key, not a
    /// parseable encoding.
    #[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
    pub fn permit_key(&self) -> String {
        format!("{}:{}", self.upstream, self.model)
    }
}

impl fmt::Display for TargetKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.upstream, self.model)
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Dialect capabilities
// ═══════════════════════════════════════════════════════════════════════════════

/// Wire dialect a provider speaks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub enum Dialect {
    /// OpenAI Chat Completions (`/v1/chat/completions`).
    OpenAiChat,
    /// Anthropic Messages (`/v1/messages`).
    AnthropicMessages,
}

/// How a provider authenticates a request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub enum AuthStyle {
    /// `Authorization: Bearer <key>` (NIM, OpenAI, OpenRouter, and the current
    /// Anthropic-typed upstreams, which are still posted to a chat-completions URL).
    Bearer,
    /// `x-api-key: <key>` + `anthropic-version` (native Anthropic Messages).
    AnthropicKey,
}

/// Provider-level facts plus the COR-24 registry values for one model.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub struct ProviderCapabilities {
    pub dialect: Dialect,
    pub auth: AuthStyle,
    /// Provider emits an SSE event stream (both current dialects do).
    pub streaming: bool,
    /// COR-24 `(provider, model)` catalog entry; `None` fields mean unknown.
    pub model: ModelCapabilities,
    /// COR-09 effort levels this target accepts (empty = never send effort).
    pub effort_levels: &'static [&'static str],
}

// ═══════════════════════════════════════════════════════════════════════════════
// Canonical request
// ═══════════════════════════════════════════════════════════════════════════════

/// Credentials and client hints for one attempt. Borrowed from config and request
/// headers; never owned, never logged (the `Debug` impl redacts the key).
pub struct Credentials<'a> {
    pub api_key: Option<&'a str>,
    /// Client `anthropic-beta`, already raw (merged by the Anthropic provider).
    pub anthropic_beta: Option<&'a str>,
    /// Client `anthropic-version`.
    pub anthropic_version: Option<&'a str>,
}

impl<'a> Credentials<'a> {
    pub fn new(api_key: Option<&'a str>) -> Self {
        Self { api_key, anthropic_beta: None, anthropic_version: None }
    }

    pub fn with_anthropic_headers(
        mut self,
        beta: Option<&'a str>,
        version: Option<&'a str>,
    ) -> Self {
        self.anthropic_beta = beta;
        self.anthropic_version = version;
        self
    }
}

impl fmt::Debug for Credentials<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("api_key", &self.api_key.map(|_| "<redacted>"))
            .field("anthropic_beta", &self.anthropic_beta)
            .field("anthropic_version", &self.anthropic_version)
            .finish()
    }
}

/// The reasoning decision, already resolved by the router.
///
/// Providers translate it; they never re-resolve the mechanism from config.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub struct ThinkingRequest {
    /// How this target accepts a reasoning hint (COR-09/COR-18).
    pub mechanism: crate::config::ThinkingMechanism,
    /// Which effort policy applies (COR-09).
    pub policy: EffortPolicy,
    /// CC's `output_config.effort`, when it sent one.
    pub client_effort: Option<String>,
    /// CC's own `thinking` object, when it sent one.
    pub client_thinking: Option<serde_json::Value>,
    /// Configured default budget for the Anthropic thinking payload.
    pub budget_tokens: Option<u32>,
}

impl ThinkingRequest {
    /// Effort to send for `model`, or `None`. Exact registry only.
    #[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
    pub fn resolve_effort(&self, model: &str) -> Option<String> {
        self.policy.resolve(
            crate::reasoning::activation::supported_effort_levels(model),
            self.client_effort.as_deref(),
        )
    }
}

/// Everything a provider needs for one attempt: the portable IR plus the resolved
/// routing and reasoning decisions.
#[derive(Debug, Clone)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub struct CanonicalRequest {
    pub ir: IrRequest,
    pub target: TargetKey,
    pub stream: bool,
    pub thinking: ThinkingRequest,
    /// Effective output cap after the context pre-check (COR-24); `None` keeps the
    /// IR's `max_tokens`.
    pub max_output_tokens: Option<u32>,
}

impl CanonicalRequest {
    /// The output budget to encode: the pre-check clamp wins over the client value.
    #[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
    pub fn effective_max_tokens(&self) -> u32 {
        self.max_output_tokens.unwrap_or(self.ir.max_tokens)
    }
}

/// Encoded wire body plus every construct the dialect could not represent.
#[derive(Debug, Clone)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub struct CanonicalPayload {
    pub body: serde_json::Value,
    /// Explicit losses (COR-25): nothing is dropped silently by an adapter.
    pub losses: Vec<IrLoss>,
}

// ═══════════════════════════════════════════════════════════════════════════════
// Canonical response / events
// ═══════════════════════════════════════════════════════════════════════════════

/// Raw upstream HTTP response, before dialect decoding.
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub struct UpstreamResponse {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: UpstreamBody,
}

impl fmt::Debug for UpstreamResponse {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        // Headers can carry upstream auth echoes: log only the status and body kind.
        f.debug_struct("UpstreamResponse")
            .field("status", &self.status)
            .field("body", &self.body.kind())
            .finish()
    }
}

/// Response body: buffered for non-streaming, incremental for streaming. One decoder
/// handles both, so providers do not grow two paths.
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub enum UpstreamBody {
    Buffered(Bytes),
    Streaming(BoxStream<'static, Result<Bytes, reqwest::Error>>),
}

impl UpstreamBody {
    #[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
    pub fn kind(&self) -> &'static str {
        match self {
            UpstreamBody::Buffered(_) => "buffered",
            UpstreamBody::Streaming(_) => "streaming",
        }
    }
}

impl fmt::Debug for UpstreamBody {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.kind())
    }
}

/// One openable content block in the canonical stream.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub enum CanonicalBlock {
    Text,
    Thinking,
    ToolUse { id: String, name: String },
}

/// Incremental content inside the open block.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub enum CanonicalDelta {
    Text(String),
    Thinking(String),
    Signature(String),
    InputJson(String),
}

/// Provider-neutral stream events. The Anthropic emitter (still in
/// `proxy::streaming`) is the only consumer that turns these into CC-visible SSE.
#[derive(Debug, Clone, PartialEq)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub enum CanonicalEvent {
    MessageStart {
        usage: IrUsage,
    },
    BlockStart {
        index: u32,
        block: CanonicalBlock,
    },
    BlockDelta {
        index: u32,
        delta: CanonicalDelta,
    },
    BlockStop {
        index: u32,
    },
    MessageDelta {
        stop_reason: Option<String>,
        usage: IrUsage,
    },
    MessageStop,
    /// Keep-alive / no-op event.
    Ping,
    /// Mid-stream error the client should see as an SSE `error` event.
    Error {
        error_type: String,
        message: String,
    },
}

// ═══════════════════════════════════════════════════════════════════════════════
// Provider errors
// ═══════════════════════════════════════════════════════════════════════════════

/// Failure of one provider operation (not an HTTP error response, which is
/// returned as `Ok(UpstreamResponse)` and classified by the router).
#[derive(Debug, thiserror::Error)]
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub enum ProviderError {
    #[error("unsupported by this provider: {0}")]
    Unsupported(String),
    #[error("transport error: {0}")]
    Transport(String),
    #[error("request build error: {0}")]
    Build(String),
    #[error("response decode error: {0}")]
    Decode(String),
}

// ═══════════════════════════════════════════════════════════════════════════════
// Shared integrations (COR-24 registry, COR error classifier)
// ═══════════════════════════════════════════════════════════════════════════════

/// COR-24 registry values for `(provider, model)`, with an explicit unknown entry:
/// an absent catalog row is "unknown", never an invented number.
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub(crate) fn registered_model_capabilities(
    provider: UpstreamType,
    model: &str,
) -> ModelCapabilities {
    crate::capabilities::lookup(provider, model).unwrap_or(ModelCapabilities {
        context_window: None,
        max_output_tokens: None,
        pricing: None,
        verification: crate::capabilities::Verification::Unverified,
    })
}

/// Parse the upstream error body and run the existing 3-layer classifier. Providers
/// refine their own dialect on top of this; the default is the shared behavior.
pub(crate) fn classify_shared(status: u16, body: &str) -> ErrorClass {
    crate::proxy::classify::classify_error(&crate::proxy::error_types::parse_upstream_error(
        status, body,
    ))
}

// ═══════════════════════════════════════════════════════════════════════════════
// The trait
// ═══════════════════════════════════════════════════════════════════════════════

/// A wire dialect: endpoint, auth, encoding, stream decoding, error classification.
///
/// Contract:
/// - `send` performs exactly ONE HTTP attempt. Retries, fallback, permits, circuit
///   breakers and rate limits belong to [`router`].
/// - Non-2xx responses are returned as `Ok(UpstreamResponse)`; only transport or
///   build failures are `Err`. `classify_error` interprets the status/body.
/// - `decode_stream` is called only for successful responses, and must terminate the
///   canonical stream with [`CanonicalEvent::MessageStop`] (even on a truncated
///   upstream stream) or yield an `Err`.
/// - Never log or store API keys.
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub trait UpstreamProvider: Send + Sync {
    /// Stable provider kind, e.g. `"openai_compat"` / `"anthropic"`.
    fn id(&self) -> &'static str;

    /// Configured upstream type this provider serves.
    fn upstream_type(&self) -> UpstreamType;

    /// Full request URL for this upstream endpoint.
    fn endpoint(&self) -> String;

    /// Dialect-specific auth headers (and required version headers).
    fn auth(&self, credentials: &Credentials<'_>) -> HeaderMap;

    /// Provider facts plus COR-24/COR-09 values for `model`.
    fn capabilities(&self, model: &str) -> ProviderCapabilities;

    /// Lower a canonical request to the wire body of this dialect.
    fn encode(&self, request: &CanonicalRequest) -> Result<CanonicalPayload, ProviderError>;

    /// One HTTP attempt, boxed so the trait stays object-safe without `async_trait`.
    fn send<'a>(
        &'a self,
        request: &'a CanonicalRequest,
        credentials: &'a Credentials<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, ProviderError>> + Send + 'a>>;

    /// Decode a buffered or streaming upstream response into canonical events.
    fn decode_stream(
        &self,
        response: UpstreamResponse,
    ) -> BoxStream<'static, Result<CanonicalEvent, ProviderError>>;

    /// Classify an upstream HTTP error into the existing COR retry classes.
    fn classify_error(&self, status: u16, body: &str) -> ErrorClass;
}

// ═══════════════════════════════════════════════════════════════════════════════
// Registry (COR-17)
// ═══════════════════════════════════════════════════════════════════════════════

/// One provider per configured upstream, resolved from the generic COR-17 registry.
#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
pub struct ProviderRegistry {
    providers: std::collections::HashMap<String, std::sync::Arc<dyn UpstreamProvider>>,
}

#[allow(dead_code)] // Executor surface: the live handler drives only endpoint/auth/classify today.
impl ProviderRegistry {
    /// Build a provider for every registered upstream. `default` always exists.
    pub fn from_config(config: &Config, client: reqwest::Client) -> Self {
        let mut providers = std::collections::HashMap::new();
        for (name, upstream) in &config.upstreams {
            let upstream_type = config.get_upstream_type(name);
            let provider = build_provider(name, &upstream.base_url, upstream_type, client.clone());
            providers.insert(name.clone(), provider);
        }
        Self { providers }
    }

    /// Provider for `upstream_name`, falling back to `default` like the rest of config.
    pub fn get(&self, upstream_name: &str) -> Option<&std::sync::Arc<dyn UpstreamProvider>> {
        self.providers.get(upstream_name).or_else(|| self.providers.get("default"))
    }
}

/// Construct the provider matching an upstream's configured type.
pub fn build_provider(
    upstream_name: &str,
    base_url: &str,
    upstream_type: UpstreamType,
    client: reqwest::Client,
) -> std::sync::Arc<dyn UpstreamProvider> {
    match upstream_type {
        UpstreamType::Anthropic => std::sync::Arc::new(
            anthropic::AnthropicPassthroughProvider::new(upstream_name, base_url),
        ),
        UpstreamType::NIM | UpstreamType::OpenAI | UpstreamType::OpenRouter => {
            std::sync::Arc::new(openai_compat::OpenAiCompatProvider::new(
                upstream_name,
                base_url,
                upstream_type,
                client,
            ))
        }
    }
}

#[cfg(test)]
#[path = "provider_test.rs"]
mod provider_test;
