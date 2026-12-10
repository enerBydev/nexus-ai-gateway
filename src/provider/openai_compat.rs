//! OpenAI-compatible provider (NIM, OpenAI, OpenRouter) for COR-07.
//!
//! Owns the Chat Completions dialect: `/v1/chat/completions`, Bearer auth, IR lowering
//! and SSE decoding into canonical events. One `send` = one HTTP attempt; retries,
//! permits and breakers stay in the router.
//!
//! Scope of the skeleton lowering: system text and plain user/assistant text. Every
//! other block is rejected explicitly ([`ProviderError::Unsupported`]) instead of being
//! dropped; the full adapter matrix is a separate front (COR-25).

use std::future::Future;
use std::pin::Pin;

use axum::http::HeaderMap;
use bytes::Bytes;
use futures::stream::BoxStream;
use futures::StreamExt;

use super::{
    classify_shared, AuthStyle, CanonicalBlock, CanonicalDelta, CanonicalEvent, CanonicalPayload,
    CanonicalRequest, Credentials, Dialect, ProviderCapabilities, ProviderError, UpstreamBody,
    UpstreamProvider, UpstreamResponse,
};
use crate::config::UpstreamType;
use crate::ir::{IrContent, IrSystem, IrUsage};
use crate::models::openai;
use crate::proxy::classify::ErrorClass;
use crate::proxy::sse::SseParser;

/// One upstream endpoint speaking OpenAI Chat Completions.
#[allow(dead_code)] // Executor surface: encode/send/decode are not driven by the live handler.
pub struct OpenAiCompatProvider {
    upstream_name: String,
    base_url: String,
    upstream_type: UpstreamType,
    client: reqwest::Client,
}

impl OpenAiCompatProvider {
    pub fn new(
        upstream_name: impl Into<String>,
        base_url: impl Into<String>,
        upstream_type: UpstreamType,
        client: reqwest::Client,
    ) -> Self {
        Self {
            upstream_name: upstream_name.into(),
            base_url: base_url.into(),
            upstream_type,
            client,
        }
    }
}

impl UpstreamProvider for OpenAiCompatProvider {
    fn id(&self) -> &'static str {
        "openai_compat"
    }

    fn upstream_type(&self) -> UpstreamType {
        self.upstream_type
    }

    fn endpoint(&self) -> String {
        format!("{}/v1/chat/completions", self.base_url.trim_end_matches('/'))
    }

    fn auth(&self, credentials: &Credentials<'_>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(key) = credentials.api_key {
            if let Ok(value) = axum::http::HeaderValue::from_str(&format!("Bearer {key}")) {
                headers.insert("authorization", value);
            }
        }
        headers
    }

    fn capabilities(&self, model: &str) -> ProviderCapabilities {
        ProviderCapabilities {
            dialect: Dialect::OpenAiChat,
            auth: AuthStyle::Bearer,
            streaming: true,
            model: super::registered_model_capabilities(self.upstream_type, model),
            effort_levels: crate::reasoning::activation::supported_effort_levels(model),
        }
    }

    fn encode(&self, request: &CanonicalRequest) -> Result<CanonicalPayload, ProviderError> {
        let mut messages = Vec::new();

        if let Some(system) = &request.ir.system {
            let text = match system {
                IrSystem::Single(text) => text.clone(),
                IrSystem::Blocks(blocks) => {
                    blocks.iter().map(|block| block.text.as_str()).collect::<Vec<_>>().join("\n\n")
                }
            };
            messages.push(openai::Message {
                role: "system".to_string(),
                content: Some(openai::MessageContent::Text(text)),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                cache_control: None,
            });
        }

        for message in &request.ir.messages {
            let mut texts = Vec::new();
            for block in message.content.blocks() {
                match block {
                    IrContent::Text { text, .. } => texts.push(text),
                    other => {
                        return Err(ProviderError::Unsupported(format!(
                            "content block '{}' is not encoded by the skeleton yet \
                             (adapter matrix front)",
                            other.kind()
                        )))
                    }
                }
            }
            if texts.is_empty() {
                continue;
            }
            messages.push(openai::Message {
                role: message.role.as_wire().to_string(),
                content: Some(openai::MessageContent::Text(texts.join("\n"))),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                cache_control: None,
            });
        }

        let effort = request.thinking.resolve_effort(&request.target.model);
        let chat_template_kwargs = match request.thinking.mechanism {
            crate::config::ThinkingMechanism::ChatTemplate => {
                Some(serde_json::json!({"enable_thinking": true, "clear_thinking": false}))
            }
            _ => None,
        };

        let body = openai::OpenAIRequest {
            model: request.target.model.clone(),
            messages,
            max_tokens: Some(request.effective_max_tokens()),
            temperature: request.ir.temperature,
            top_p: request.ir.top_p,
            stop: request.ir.stop_sequences.clone(),
            stream: if request.stream { Some(true) } else { None },
            stream_options: if request.stream {
                Some(serde_json::json!({"include_usage": true}))
            } else {
                None
            },
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            chat_template_kwargs,
            reasoning_effort: effort,
            thinking: None,
            response_format: None,
            top_k: None,
            metadata: None,
            context_management: None,
        };

        let body =
            serde_json::to_value(&body).map_err(|err| ProviderError::Build(err.to_string()))?;
        Ok(CanonicalPayload { body, losses: Vec::new() })
    }

    fn send<'a>(
        &'a self,
        request: &'a CanonicalRequest,
        credentials: &'a Credentials<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<UpstreamResponse, ProviderError>> + Send + 'a>> {
        Box::pin(async move {
            let payload = self.encode(request)?;
            let mut builder = self.client.post(self.endpoint()).json(&payload.body);
            if request.stream {
                // NIM sends HTTP/2 GOAWAY that kills long streams (CR2-fix).
                builder = builder.version(reqwest::Version::HTTP_11);
            }
            for (name, value) in self.auth(credentials).iter() {
                builder = builder.header(name, value);
            }
            // No total timeout here: streams are unbounded. The executor applies the
            // first-byte budget and the per-chunk timeout.
            let response =
                builder.send().await.map_err(|err| ProviderError::Transport(err.to_string()))?;
            let status = response.status().as_u16();
            let headers = response.headers().clone();
            let body = if request.stream {
                UpstreamBody::Streaming(response.bytes_stream().boxed())
            } else {
                let bytes = response
                    .bytes()
                    .await
                    .map_err(|err| ProviderError::Transport(err.to_string()))?;
                UpstreamBody::Buffered(bytes)
            };
            Ok(UpstreamResponse { status, headers, body })
        })
    }

    fn decode_stream(
        &self,
        response: UpstreamResponse,
    ) -> BoxStream<'static, Result<CanonicalEvent, ProviderError>> {
        match response.body {
            UpstreamBody::Buffered(bytes) => {
                Box::pin(futures::stream::iter(decode_buffered(&bytes)))
            }
            UpstreamBody::Streaming(stream) => Box::pin(decode_sse(stream)),
        }
    }

    fn classify_error(&self, status: u16, body: &str) -> ErrorClass {
        classify_shared(status, body)
    }
}

/// Decode a complete Chat Completions body into canonical events.
fn decode_buffered(body: &[u8]) -> Vec<Result<CanonicalEvent, ProviderError>> {
    let response: openai::OpenAIResponse = match serde_json::from_slice(body) {
        Ok(response) => response,
        Err(err) => return vec![Err(ProviderError::Decode(err.to_string()))],
    };
    let usage = response.usage.as_ref().map(IrUsage::from_openai).unwrap_or_default();
    let mut events = vec![Ok(CanonicalEvent::MessageStart { usage: usage.clone() })];
    let Some(choice) = response.choices.first() else {
        events.push(Err(ProviderError::Decode("response has no choices".to_string())));
        return events;
    };

    let mut index = 0u32;
    let reasoning = choice.message.reasoning_content.as_ref().or(choice.message.reasoning.as_ref());
    if let Some(reasoning) = reasoning {
        events.push(Ok(CanonicalEvent::BlockStart { index, block: CanonicalBlock::Thinking }));
        events.push(Ok(CanonicalEvent::BlockDelta {
            index,
            delta: CanonicalDelta::Thinking(reasoning.clone()),
        }));
        events.push(Ok(CanonicalEvent::BlockStop { index }));
        index += 1;
    }
    if let Some(content) = &choice.message.content {
        // `content` is a string or an array of typed parts on the wire; only the text
        // survives into the canonical event model (the same lowering the live path uses).
        let text = crate::adapters::chat::ChatContent::from_value(content).text;
        events.push(Ok(CanonicalEvent::BlockStart { index, block: CanonicalBlock::Text }));
        events.push(Ok(CanonicalEvent::BlockDelta { index, delta: CanonicalDelta::Text(text) }));
        events.push(Ok(CanonicalEvent::BlockStop { index }));
        index += 1;
    }
    for call in choice.message.tool_calls.iter().flatten() {
        events.push(Ok(CanonicalEvent::BlockStart {
            index,
            block: CanonicalBlock::ToolUse {
                id: call.id.clone(),
                name: call.function.name.clone(),
            },
        }));
        events.push(Ok(CanonicalEvent::BlockDelta {
            index,
            delta: CanonicalDelta::InputJson(call.function.arguments.clone()),
        }));
        events.push(Ok(CanonicalEvent::BlockStop { index }));
        index += 1;
    }

    events.push(Ok(CanonicalEvent::MessageDelta {
        stop_reason: choice.finish_reason.clone(),
        usage,
    }));
    events.push(Ok(CanonicalEvent::MessageStop));
    events
}

/// Which canonical block is currently open, and the upstream tool index it maps to.
enum OpenKind {
    Text,
    Thinking,
    Tool { upstream_index: usize },
}

struct OpenBlock {
    index: u32,
    kind: OpenKind,
}

/// Incremental OpenAI chunk -> canonical event state machine.
#[derive(Default)]
struct StreamDecoder {
    next_index: u32,
    open: Option<OpenBlock>,
    stop_reason: Option<String>,
    usage: IrUsage,
    started: bool,
    finished: bool,
}

#[allow(dead_code)] // Executor surface: encode/send/decode are not driven by the live handler.
impl StreamDecoder {
    fn ensure_start(&mut self, out: &mut Vec<Result<CanonicalEvent, ProviderError>>) {
        if !self.started {
            self.started = true;
            out.push(Ok(CanonicalEvent::MessageStart { usage: IrUsage::default() }));
        }
    }

    fn close_open(&mut self, out: &mut Vec<Result<CanonicalEvent, ProviderError>>) {
        if let Some(open) = self.open.take() {
            out.push(Ok(CanonicalEvent::BlockStop { index: open.index }));
        }
    }

    fn open_block(
        &mut self,
        block: CanonicalBlock,
        kind: OpenKind,
        out: &mut Vec<Result<CanonicalEvent, ProviderError>>,
    ) -> u32 {
        self.close_open(out);
        let index = self.next_index;
        self.next_index += 1;
        out.push(Ok(CanonicalEvent::BlockStart { index, block }));
        self.open = Some(OpenBlock { index, kind });
        index
    }

    fn push_data(&mut self, data: &str) -> Vec<Result<CanonicalEvent, ProviderError>> {
        let mut out = Vec::new();
        if data.trim() == "[DONE]" {
            self.finish_into(&mut out);
            return out;
        }
        let chunk: openai::StreamChunk = match serde_json::from_str(data) {
            Ok(chunk) => chunk,
            Err(err) => {
                out.push(Err(ProviderError::Decode(err.to_string())));
                return out;
            }
        };
        self.ensure_start(&mut out);
        if let Some(usage) = chunk.usage.as_ref() {
            self.usage = IrUsage::from_openai(usage);
        }
        let Some(choice) = chunk.choices.first() else {
            return out;
        };

        let reasoning = choice.delta.reasoning_content.as_ref().or(choice.delta.reasoning.as_ref());
        if let Some(reasoning) = reasoning {
            if !matches!(self.open.as_ref().map(|open| &open.kind), Some(OpenKind::Thinking)) {
                self.open_block(CanonicalBlock::Thinking, OpenKind::Thinking, &mut out);
            }
            if let Some(open) = self.open.as_ref() {
                out.push(Ok(CanonicalEvent::BlockDelta {
                    index: open.index,
                    delta: CanonicalDelta::Thinking(reasoning.clone()),
                }));
            }
        }

        if let Some(content) = &choice.delta.content {
            // A stream delta may also carry typed parts; keep only the text.
            let text = crate::adapters::chat::ChatContent::from_value(content).text;
            if !text.is_empty() {
                if !matches!(self.open.as_ref().map(|open| &open.kind), Some(OpenKind::Text)) {
                    self.open_block(CanonicalBlock::Text, OpenKind::Text, &mut out);
                }
                if let Some(open) = self.open.as_ref() {
                    out.push(Ok(CanonicalEvent::BlockDelta {
                        index: open.index,
                        delta: CanonicalDelta::Text(text),
                    }));
                }
            }
        }

        for call in choice.delta.tool_calls.iter().flatten() {
            let same_tool = matches!(
                self.open.as_ref().map(|open| &open.kind),
                Some(OpenKind::Tool { upstream_index }) if *upstream_index == call.index
            );
            if !same_tool {
                self.open_block(
                    CanonicalBlock::ToolUse {
                        id: call.id.clone().unwrap_or_default(),
                        name: call
                            .function
                            .as_ref()
                            .and_then(|function| function.name.clone())
                            .unwrap_or_default(),
                    },
                    OpenKind::Tool { upstream_index: call.index },
                    &mut out,
                );
            }
            if let Some(open) = self.open.as_ref() {
                if let Some(arguments) =
                    call.function.as_ref().and_then(|function| function.arguments.as_ref())
                {
                    out.push(Ok(CanonicalEvent::BlockDelta {
                        index: open.index,
                        delta: CanonicalDelta::InputJson(arguments.clone()),
                    }));
                }
            }
        }

        if let Some(reason) = &choice.finish_reason {
            self.stop_reason = Some(reason.clone());
        }
        out
    }

    fn finish_into(&mut self, out: &mut Vec<Result<CanonicalEvent, ProviderError>>) {
        if self.finished {
            return;
        }
        self.ensure_start(out);
        self.close_open(out);
        out.push(Ok(CanonicalEvent::MessageDelta {
            stop_reason: self.stop_reason.clone(),
            usage: self.usage.clone(),
        }));
        out.push(Ok(CanonicalEvent::MessageStop));
        self.finished = true;
    }
}

/// Decode an SSE body incrementally. A truncated stream still ends with a
/// `MessageStop` so the client is never left without a terminal event.
fn decode_sse(
    stream: BoxStream<'static, Result<Bytes, reqwest::Error>>,
) -> impl futures::Stream<Item = Result<CanonicalEvent, ProviderError>> + Send {
    async_stream::stream! {
        let mut parser = SseParser::new(crate::proxy::retry::MAX_SSE_BUFFER);
        let mut decoder = StreamDecoder::default();
        let mut stream = stream;

        while let Some(chunk) = stream.next().await {
            match chunk {
                Ok(bytes) => {
                    if let Err(err) = parser.push(&bytes) {
                        let limit = match err {
                            crate::proxy::sse::SseError::BufferOverflow { limit } => limit,
                        };
                        yield Err(ProviderError::Decode(format!(
                            "SSE buffer overflow (limit {limit} bytes)"
                        )));
                        return;
                    }
                    while let Some(event) = parser.next_event() {
                        for event in decoder.push_data(&event.data) {
                            yield event;
                        }
                    }
                }
                Err(err) => {
                    yield Err(ProviderError::Transport(err.to_string()));
                    return;
                }
            }
        }

        let mut tail = Vec::new();
        decoder.finish_into(&mut tail);
        for event in tail {
            yield event;
        }
    }
}

#[cfg(test)]
#[path = "openai_compat_test.rs"]
mod openai_compat_test;
