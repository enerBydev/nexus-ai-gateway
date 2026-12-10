//! Anthropic Messages provider (COR-07).
//!
//! This is the passthrough dialect: the canonical IR is already Anthropic-shaped, so
//! lowering is the identity (`ir::round_trip_anthropic` is the lossless primitive).
//! The actual passthrough is a separate front, so this provider is a stub for the
//! payload path: it resolves endpoint/auth/capabilities/classification and reports
//! [`ProviderError::Unsupported`] for encode/send/decode.

use axum::http::HeaderMap;
use futures::stream::BoxStream;

use super::{
    classify_shared, AuthStyle, Credentials, Dialect, ProviderCapabilities, ProviderError,
    UpstreamProvider, UpstreamResponse,
};
use crate::config::UpstreamType;
use crate::proxy::classify::ErrorClass;

/// Anthropic Messages dialect bound to one named upstream.
#[allow(dead_code)] // Executor surface: the live passthrough calls endpoint/auth/classify only.
pub struct AnthropicPassthroughProvider {
    upstream_name: String,
    base_url: String,
}

impl AnthropicPassthroughProvider {
    pub fn new(upstream_name: impl Into<String>, base_url: impl Into<String>) -> Self {
        Self { upstream_name: upstream_name.into(), base_url: base_url.into() }
    }

    #[allow(dead_code)] // Executor surface: the live passthrough calls endpoint/auth/classify only.
    fn unsupported<T>(&self, what: &str) -> Result<T, ProviderError> {
        Err(ProviderError::Unsupported(format!(
            "anthropic {what} for upstream '{}' is a separate COR-07 front",
            self.upstream_name
        )))
    }
}

impl UpstreamProvider for AnthropicPassthroughProvider {
    fn id(&self) -> &'static str {
        "anthropic"
    }

    fn upstream_type(&self) -> UpstreamType {
        UpstreamType::Anthropic
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/messages", self.base_url.trim_end_matches('/'))
    }

    fn auth(&self, credentials: &Credentials<'_>) -> HeaderMap {
        // Reuse the COR-14 header resolution: client betas merged with the proxy
        // minimums, version forwarded or defaulted.
        let client = crate::proxy::headers::ClientHeaders {
            anthropic_beta: credentials.anthropic_beta.map(str::to_string),
            anthropic_version: credentials.anthropic_version.map(str::to_string),
        };
        let mut headers = HeaderMap::new();
        if let Some(key) = credentials.api_key {
            if let Ok(value) = axum::http::HeaderValue::from_str(key) {
                headers.insert("x-api-key", value);
            }
        }
        if let Ok(value) = axum::http::HeaderValue::from_str(&client.resolve_anthropic_beta()) {
            headers.insert("anthropic-beta", value);
        }
        if let Ok(value) = axum::http::HeaderValue::from_str(client.resolve_anthropic_version()) {
            headers.insert("anthropic-version", value);
        }
        headers
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        ProviderCapabilities {
            dialect: Dialect::AnthropicMessages,
            auth: AuthStyle::AnthropicKey,
            streaming: true,
            model: super::registered_model_capabilities(UpstreamType::Anthropic, model),
            effort_levels: crate::reasoning::activation::supported_effort_levels(model),
        }
    }

    fn encode(
        &self,
        _request: &super::CanonicalRequest,
    ) -> Result<super::CanonicalPayload, ProviderError> {
        self.unsupported("encode")
    }

    fn send<'a>(
        &'a self,
        _request: &'a super::CanonicalRequest,
        _credentials: &'a Credentials<'a>,
    ) -> std::pin::Pin<
        Box<dyn std::future::Future<Output = Result<UpstreamResponse, ProviderError>> + Send + 'a>,
    > {
        Box::pin(async move { self.unsupported("send") })
    }

    fn decode_stream(
        &self,
        _response: UpstreamResponse,
    ) -> BoxStream<'static, Result<super::CanonicalEvent, ProviderError>> {
        let error = ProviderError::Unsupported(
            "anthropic decode_stream is a separate COR-07 front".to_string(),
        );
        Box::pin(futures::stream::once(async move { Err(error) }))
    }

    fn classify_error(&self, status: u16, body: &str) -> ErrorClass {
        classify_shared(status, body)
    }
}
