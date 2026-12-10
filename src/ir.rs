//! COR-25: canonical intermediate representation (IR) for Anthropic-shaped traffic.
//!
//! The proxy used to translate straight from wire types into OpenAI messages, so
//! anything the destination could not express was lost on the way: unknown/future
//! blocks were skipped silently, images inside a `tool_result` were flattened away,
//! and tool results were reordered in front of the text of the same message.
//!
//! The IR is the canonical shape in between. It preserves block ORDER, keeps
//! `tool_result` content as structured blocks (text, images, unknowns) and keeps
//! unknown blocks verbatim, in place. Two adapters build on it:
//!
//! - Anthropic -> IR -> Anthropic is a lossless round-trip (identical JSON).
//! - Anthropic -> IR -> OpenAI (in `transform`) preserves everything OpenAI can
//!   represent and reports an explicit [`IrLoss`] for everything it cannot;
//!   nothing is dropped without a diagnostic.

use crate::models::anthropic;
use serde_json::Value;

// ═══════════════════════════════════════════════════════════════════════════════
// Messages and content
// ═══════════════════════════════════════════════════════════════════════════════

/// Role of a conversation message. `Other` keeps a non-standard role verbatim so the
/// Anthropic round-trip stays lossless.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrRole {
    User,
    Assistant,
    Other(String),
}

impl IrRole {
    pub fn from_wire(role: &str) -> Self {
        match role {
            "user" => IrRole::User,
            "assistant" => IrRole::Assistant,
            other => IrRole::Other(other.to_string()),
        }
    }

    pub fn as_wire(&self) -> &str {
        match self {
            IrRole::User => "user",
            IrRole::Assistant => "assistant",
            IrRole::Other(role) => role,
        }
    }
}

/// An image source, independent of the wire dialect.
#[derive(Debug, Clone, PartialEq)]
pub struct IrImageSource {
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

/// One content block, in its original position.
#[derive(Debug, Clone, PartialEq)]
pub enum IrContent {
    Text {
        text: String,
        cache_control: Option<Value>,
    },
    Image {
        source: IrImageSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: IrToolResultContent,
        is_error: Option<bool>,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    /// Unknown/future block kept verbatim (e.g. `server_tool_use`,
    /// `web_fetch_tool_result`), so it is never silently discarded.
    Unknown(Value),
}

impl IrContent {
    /// Short, value-free label for diagnostics (never the payload).
    pub fn kind(&self) -> &str {
        match self {
            IrContent::Text { .. } => "text",
            IrContent::Image { .. } => "image",
            IrContent::ToolUse { .. } => "tool_use",
            IrContent::ToolResult { .. } => "tool_result",
            IrContent::Thinking { .. } => "thinking",
            IrContent::Unknown(raw) => raw.get("type").and_then(Value::as_str).unwrap_or("unknown"),
        }
    }
}

/// Tool result content: a plain string or structured blocks (which may carry images
/// and unknown blocks, both preserved by the IR).
#[derive(Debug, Clone, PartialEq)]
pub enum IrToolResultContent {
    Text(String),
    Blocks(Vec<IrContent>),
}

/// Message content: a plain string or an ordered list of blocks.
#[derive(Debug, Clone, PartialEq)]
pub enum IrMessageContent {
    Text(String),
    Blocks(Vec<IrContent>),
}

impl IrMessageContent {
    /// Ordered blocks; a plain string is one text block.
    #[allow(dead_code)] // Used by the IR tests and the upcoming provider adapters.
    pub fn blocks(&self) -> Vec<IrContent> {
        match self {
            IrMessageContent::Text(text) => {
                vec![IrContent::Text { text: text.clone(), cache_control: None }]
            }
            IrMessageContent::Blocks(blocks) => blocks.clone(),
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct IrMessage {
    pub role: IrRole,
    pub content: IrMessageContent,
    /// Unknown message-level fields, kept verbatim.
    pub extra: Value,
}

// ═══════════════════════════════════════════════════════════════════════════════
// System prompt, tools, request
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq)]
pub struct IrSystemBlock {
    pub block_type: String,
    pub text: String,
    pub cache_control: Option<Value>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum IrSystem {
    Single(String),
    Blocks(Vec<IrSystemBlock>),
}

#[derive(Debug, Clone, PartialEq)]
pub struct IrTool {
    pub name: String,
    pub description: Option<String>,
    pub input_schema: Value,
    pub tool_type: Option<String>,
}

/// Canonical request. Every Anthropic request field has a home here, so
/// Anthropic -> IR -> Anthropic is lossless.
#[derive(Debug, Clone, PartialEq)]
pub struct IrRequest {
    pub model: String,
    pub messages: Vec<IrMessage>,
    pub max_tokens: u32,
    pub system: Option<IrSystem>,
    pub temperature: Option<f32>,
    pub top_p: Option<f32>,
    pub top_k: Option<u32>,
    pub stop_sequences: Option<Vec<String>>,
    pub stream: Option<bool>,
    pub tools: Option<Vec<IrTool>>,
    pub metadata: Option<Value>,
    /// Unknown top-level fields, kept verbatim.
    pub extra: Value,
}

// ═══════════════════════════════════════════════════════════════════════════════
// Usage
// ═══════════════════════════════════════════════════════════════════════════════

#[derive(Debug, Clone, PartialEq)]
pub struct IrCacheCreation {
    pub ephemeral_5m_input_tokens: Option<u32>,
    pub ephemeral_1h_input_tokens: Option<u32>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IrServerToolUse {
    pub web_search_requests: Option<u32>,
    pub web_fetch_requests: Option<u32>,
}

/// Canonical token accounting. Adapters fill it from whichever dialect reported the
/// numbers; the fields keep the Anthropic split (input excludes cache reads).
#[derive(Debug, Clone, Default, PartialEq)]
pub struct IrUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    pub cache_creation_input_tokens: Option<u32>,
    pub cache_read_input_tokens: Option<u32>,
    pub cache_creation: Option<IrCacheCreation>,
    pub server_tool_use: Option<IrServerToolUse>,
    pub service_tier: Option<String>,
    pub speed: Option<String>,
    pub inference_geo: Option<String>,
    pub iterations: Option<u32>,
}

impl IrUsage {
    /// From OpenAI-compatible usage: `prompt_tokens` includes cached tokens, while the
    /// IR follows the Anthropic convention (`input_tokens` is the non-cached part).
    #[allow(dead_code)] // Used by the token-accounting path and its tests.
    pub fn from_openai(usage: &crate::models::openai::Usage) -> Self {
        let cached = usage
            .prompt_tokens_details
            .as_ref()
            .map(|d| d.cached_tokens)
            .unwrap_or(0)
            .min(usage.prompt_tokens);
        IrUsage {
            input_tokens: usage.prompt_tokens - cached,
            output_tokens: usage.completion_tokens,
            cache_read_input_tokens: Some(cached),
            ..Default::default()
        }
    }

    /// Total prompt-side tokens (fresh + cached), the number comparable with an
    /// upstream's `prompt_tokens`.
    #[allow(dead_code)] // Used by the token-accounting path and its tests.
    pub fn total_input(&self) -> u32 {
        self.input_tokens
            .saturating_add(self.cache_read_input_tokens.unwrap_or(0))
            .saturating_add(self.cache_creation_input_tokens.unwrap_or(0))
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Explicit loss reporting for non-Anthropic destinations
// ═══════════════════════════════════════════════════════════════════════════════

/// A piece of the IR a destination cannot represent. Every variant is reported by
/// the lowering code; none is ever dropped silently (COR-25).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IrLoss {
    /// A top-level unknown/future block has no OpenAI representation.
    UnknownBlock { block_type: String },
    /// An unknown block nested inside a tool_result.
    ToolResultUnknownBlock { block_type: String },
    /// An image inside a tool_result: OpenAI tool messages are text-only.
    ToolResultImage,
    /// A non-text block (tool_use, thinking, ...) nested inside a tool_result.
    ToolResultBlock { block_type: String },
    /// `is_error` has no OpenAI tool-message field.
    ToolResultIsError,
}

impl IrLoss {
    /// Value-free description for logs and tests.
    pub fn describe(&self) -> String {
        match self {
            IrLoss::UnknownBlock { block_type } => {
                format!("unknown content block '{block_type}' cannot be represented")
            }
            IrLoss::ToolResultUnknownBlock { block_type } => {
                format!("unknown block '{block_type}' inside tool_result cannot be represented")
            }
            IrLoss::ToolResultImage => {
                "image inside tool_result cannot be represented (text-only tool message)"
                    .to_string()
            }
            IrLoss::ToolResultBlock { block_type } => {
                format!("'{block_type}' block inside tool_result cannot be represented")
            }
            IrLoss::ToolResultIsError => {
                "tool_result is_error flag cannot be represented".to_string()
            }
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Anthropic adapter
// ═══════════════════════════════════════════════════════════════════════════════

impl From<&anthropic::ContentBlock> for IrContent {
    fn from(block: &anthropic::ContentBlock) -> Self {
        match block {
            anthropic::ContentBlock::Text { text, cache_control } => {
                IrContent::Text { text: text.clone(), cache_control: cache_control.clone() }
            }
            anthropic::ContentBlock::Image { source } => IrContent::Image {
                source: IrImageSource {
                    source_type: source.source_type.clone(),
                    media_type: source.media_type.clone(),
                    data: source.data.clone(),
                },
            },
            anthropic::ContentBlock::ToolUse { id, name, input } => {
                IrContent::ToolUse { id: id.clone(), name: name.clone(), input: input.clone() }
            }
            anthropic::ContentBlock::ToolResult { tool_use_id, content, is_error } => {
                IrContent::ToolResult {
                    tool_use_id: tool_use_id.clone(),
                    content: match content {
                        anthropic::ToolResultContent::Text(text) => {
                            IrToolResultContent::Text(text.clone())
                        }
                        anthropic::ToolResultContent::Blocks(blocks) => {
                            IrToolResultContent::Blocks(
                                blocks.iter().map(IrContent::from).collect(),
                            )
                        }
                    },
                    is_error: *is_error,
                }
            }
            anthropic::ContentBlock::Thinking { thinking, signature } => {
                IrContent::Thinking { thinking: thinking.clone(), signature: signature.clone() }
            }
            anthropic::ContentBlock::Unknown(raw) => IrContent::Unknown(raw.clone()),
        }
    }
}

impl From<&IrContent> for anthropic::ContentBlock {
    fn from(block: &IrContent) -> Self {
        match block {
            IrContent::Text { text, cache_control } => anthropic::ContentBlock::Text {
                text: text.clone(),
                cache_control: cache_control.clone(),
            },
            IrContent::Image { source } => anthropic::ContentBlock::Image {
                source: anthropic::ImageSource {
                    source_type: source.source_type.clone(),
                    media_type: source.media_type.clone(),
                    data: source.data.clone(),
                },
            },
            IrContent::ToolUse { id, name, input } => anthropic::ContentBlock::ToolUse {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            },
            IrContent::ToolResult { tool_use_id, content, is_error } => {
                anthropic::ContentBlock::ToolResult {
                    tool_use_id: tool_use_id.clone(),
                    content: match content {
                        IrToolResultContent::Text(text) => {
                            anthropic::ToolResultContent::Text(text.clone())
                        }
                        IrToolResultContent::Blocks(blocks) => {
                            anthropic::ToolResultContent::Blocks(
                                blocks.iter().map(anthropic::ContentBlock::from).collect(),
                            )
                        }
                    },
                    is_error: *is_error,
                }
            }
            IrContent::Thinking { thinking, signature } => anthropic::ContentBlock::Thinking {
                thinking: thinking.clone(),
                signature: signature.clone(),
            },
            IrContent::Unknown(raw) => anthropic::ContentBlock::Unknown(raw.clone()),
        }
    }
}

impl From<&anthropic::Message> for IrMessage {
    fn from(msg: &anthropic::Message) -> Self {
        IrMessage {
            role: IrRole::from_wire(&msg.role),
            content: match &msg.content {
                anthropic::MessageContent::Text(text) => IrMessageContent::Text(text.clone()),
                anthropic::MessageContent::Blocks(blocks) => {
                    IrMessageContent::Blocks(blocks.iter().map(IrContent::from).collect())
                }
            },
            extra: msg.extra.clone(),
        }
    }
}

impl From<&IrMessage> for anthropic::Message {
    fn from(msg: &IrMessage) -> Self {
        anthropic::Message {
            role: msg.role.as_wire().to_string(),
            content: match &msg.content {
                IrMessageContent::Text(text) => anthropic::MessageContent::Text(text.clone()),
                IrMessageContent::Blocks(blocks) => anthropic::MessageContent::Blocks(
                    blocks.iter().map(anthropic::ContentBlock::from).collect(),
                ),
            },
            extra: msg.extra.clone(),
        }
    }
}

impl From<&anthropic::SystemPrompt> for IrSystem {
    fn from(system: &anthropic::SystemPrompt) -> Self {
        match system {
            anthropic::SystemPrompt::Single(text) => IrSystem::Single(text.clone()),
            anthropic::SystemPrompt::Multiple(blocks) => IrSystem::Blocks(
                blocks
                    .iter()
                    .map(|b| IrSystemBlock {
                        block_type: b.message_type.clone(),
                        text: b.text.clone(),
                        cache_control: b.cache_control.clone(),
                    })
                    .collect(),
            ),
        }
    }
}

impl From<&IrSystem> for anthropic::SystemPrompt {
    fn from(system: &IrSystem) -> Self {
        match system {
            IrSystem::Single(text) => anthropic::SystemPrompt::Single(text.clone()),
            IrSystem::Blocks(blocks) => anthropic::SystemPrompt::Multiple(
                blocks
                    .iter()
                    .map(|b| anthropic::SystemMessage {
                        message_type: b.block_type.clone(),
                        text: b.text.clone(),
                        cache_control: b.cache_control.clone(),
                    })
                    .collect(),
            ),
        }
    }
}

impl From<&anthropic::Tool> for IrTool {
    fn from(tool: &anthropic::Tool) -> Self {
        IrTool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            tool_type: tool.tool_type.clone(),
        }
    }
}

impl From<&IrTool> for anthropic::Tool {
    fn from(tool: &IrTool) -> Self {
        anthropic::Tool {
            name: tool.name.clone(),
            description: tool.description.clone(),
            input_schema: tool.input_schema.clone(),
            tool_type: tool.tool_type.clone(),
        }
    }
}

impl From<&anthropic::Usage> for IrUsage {
    fn from(usage: &anthropic::Usage) -> Self {
        IrUsage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            cache_read_input_tokens: usage.cache_read_input_tokens,
            cache_creation: usage.cache_creation.as_ref().map(|c| IrCacheCreation {
                ephemeral_5m_input_tokens: c.ephemeral_5m_input_tokens,
                ephemeral_1h_input_tokens: c.ephemeral_1h_input_tokens,
            }),
            server_tool_use: usage.server_tool_use.as_ref().map(|s| IrServerToolUse {
                web_search_requests: s.web_search_requests,
                web_fetch_requests: s.web_fetch_requests,
            }),
            service_tier: usage.service_tier.clone(),
            speed: usage.speed.clone(),
            inference_geo: usage.inference_geo.clone(),
            iterations: usage.iterations,
        }
    }
}

impl From<&IrUsage> for anthropic::Usage {
    fn from(usage: &IrUsage) -> Self {
        anthropic::Usage {
            input_tokens: usage.input_tokens,
            output_tokens: usage.output_tokens,
            cache_creation_input_tokens: usage.cache_creation_input_tokens,
            cache_read_input_tokens: usage.cache_read_input_tokens,
            cache_creation: usage.cache_creation.as_ref().map(|c| anthropic::CacheCreation {
                ephemeral_5m_input_tokens: c.ephemeral_5m_input_tokens,
                ephemeral_1h_input_tokens: c.ephemeral_1h_input_tokens,
            }),
            server_tool_use: usage.server_tool_use.as_ref().map(|s| anthropic::ServerToolUse {
                web_search_requests: s.web_search_requests,
                web_fetch_requests: s.web_fetch_requests,
            }),
            service_tier: usage.service_tier.clone(),
            speed: usage.speed.clone(),
            inference_geo: usage.inference_geo.clone(),
            iterations: usage.iterations,
        }
    }
}

impl From<&anthropic::AnthropicRequest> for IrRequest {
    fn from(req: &anthropic::AnthropicRequest) -> Self {
        IrRequest {
            model: req.model.clone(),
            messages: req.messages.iter().map(IrMessage::from).collect(),
            max_tokens: req.max_tokens,
            system: req.system.as_ref().map(IrSystem::from),
            temperature: req.temperature,
            top_p: req.top_p,
            top_k: req.top_k,
            stop_sequences: req.stop_sequences.clone(),
            stream: req.stream,
            tools: req.tools.as_ref().map(|tools| tools.iter().map(IrTool::from).collect()),
            metadata: req.metadata.clone(),
            extra: req.extra.clone(),
        }
    }
}

impl From<&IrRequest> for anthropic::AnthropicRequest {
    fn from(req: &IrRequest) -> Self {
        anthropic::AnthropicRequest {
            model: req.model.clone(),
            messages: req.messages.iter().map(anthropic::Message::from).collect(),
            max_tokens: req.max_tokens,
            system: req.system.as_ref().map(anthropic::SystemPrompt::from),
            temperature: req.temperature,
            top_p: req.top_p,
            top_k: req.top_k,
            stop_sequences: req.stop_sequences.clone(),
            stream: req.stream,
            tools: req
                .tools
                .as_ref()
                .map(|tools| tools.iter().map(anthropic::Tool::from).collect()),
            metadata: req.metadata.clone(),
            extra: req.extra.clone(),
        }
    }
}

/// Anthropic -> IR -> Anthropic round-trip (the canonical form is lossless).
#[allow(dead_code)] // Used by tests and the future Anthropic passthrough (COR-07).
pub fn round_trip_anthropic(req: &anthropic::AnthropicRequest) -> anthropic::AnthropicRequest {
    let ir = IrRequest::from(req);
    anthropic::AnthropicRequest::from(&ir)
}

#[cfg(test)]
#[path = "ir_test.rs"]
mod ir_test;
