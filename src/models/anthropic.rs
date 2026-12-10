use serde::{Deserialize, Serialize};
use serde_json::Value;

/// Anthropic API request structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicRequest {
    pub model: String,
    pub messages: Vec<Message>,
    pub max_tokens: u32,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system: Option<SystemPrompt>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temperature: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_p: Option<f32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub top_k: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stop_sequences: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub stream: Option<bool>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tools: Option<Vec<Tool>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<Value>,
    #[serde(flatten)]
    pub extra: Value,
}

/// System prompt can be a string or array of strings
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum SystemPrompt {
    Single(String),
    Multiple(Vec<SystemMessage>),
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SystemMessage {
    #[serde(rename = "type")]
    pub message_type: String,
    pub text: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_control: Option<Value>,
}

/// Message in conversation
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub role: String,
    pub content: MessageContent,
    #[serde(flatten)]
    pub extra: Value,
}

/// Message content can be a string or array of content blocks
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum MessageContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

/// Tool result content: string or array of ContentBlocks
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ToolResultContent {
    Text(String),
    Blocks(Vec<ContentBlock>),
}

impl Default for ToolResultContent {
    fn default() -> Self {
        ToolResultContent::Text(String::new())
    }
}

/// Content block types
///
/// COR-25: `Unknown` keeps the whole raw block (not just a unit marker), so a
/// `server_tool_use`, `web_fetch_tool_result` or any future block type survives the
/// Anthropic->IR->Anthropic round-trip instead of being silently discarded. Serde is
/// implemented by hand below: the known types use `KnownContentBlock`, everything else
/// is kept verbatim.
#[derive(Debug, Clone)]
pub enum ContentBlock {
    Text {
        text: String,
        cache_control: Option<Value>,
    },
    Image {
        source: ImageSource,
    },
    ToolUse {
        id: String,
        name: String,
        input: Value,
    },
    ToolResult {
        tool_use_id: String,
        content: ToolResultContent,
        is_error: Option<bool>,
    },
    Thinking {
        thinking: String,
        signature: Option<String>,
    },
    /// Catch-all for unknown/future content block types, kept verbatim.
    Unknown(Value),
}

/// Wire shape of the KNOWN content block types. Used only to (de)serialize
/// [`ContentBlock`]: unknown types never reach it, they become `Unknown(raw)`.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
enum KnownContentBlock {
    #[serde(rename = "text")]
    Text {
        text: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        cache_control: Option<Value>,
    },
    #[serde(rename = "image")]
    Image { source: ImageSource },
    #[serde(rename = "tool_use")]
    ToolUse { id: String, name: String, input: Value },
    #[serde(rename = "tool_result")]
    ToolResult {
        tool_use_id: String,
        #[serde(default)]
        content: ToolResultContent,
        #[serde(skip_serializing_if = "Option::is_none")]
        is_error: Option<bool>,
    },
    #[serde(rename = "thinking")]
    Thinking {
        thinking: String,
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
}

/// The wire `type` values `KnownContentBlock` can decode.
const KNOWN_BLOCK_TYPES: &[&str] = &["text", "image", "tool_use", "tool_result", "thinking"];

impl From<KnownContentBlock> for ContentBlock {
    fn from(known: KnownContentBlock) -> Self {
        match known {
            KnownContentBlock::Text { text, cache_control } => {
                ContentBlock::Text { text, cache_control }
            }
            KnownContentBlock::Image { source } => ContentBlock::Image { source },
            KnownContentBlock::ToolUse { id, name, input } => {
                ContentBlock::ToolUse { id, name, input }
            }
            KnownContentBlock::ToolResult { tool_use_id, content, is_error } => {
                ContentBlock::ToolResult { tool_use_id, content, is_error }
            }
            KnownContentBlock::Thinking { thinking, signature } => {
                ContentBlock::Thinking { thinking, signature }
            }
        }
    }
}

impl TryFrom<&ContentBlock> for KnownContentBlock {
    type Error = ();

    fn try_from(block: &ContentBlock) -> Result<Self, Self::Error> {
        Ok(match block {
            ContentBlock::Text { text, cache_control } => {
                KnownContentBlock::Text { text: text.clone(), cache_control: cache_control.clone() }
            }
            ContentBlock::Image { source } => KnownContentBlock::Image { source: source.clone() },
            ContentBlock::ToolUse { id, name, input } => KnownContentBlock::ToolUse {
                id: id.clone(),
                name: name.clone(),
                input: input.clone(),
            },
            ContentBlock::ToolResult { tool_use_id, content, is_error } => {
                KnownContentBlock::ToolResult {
                    tool_use_id: tool_use_id.clone(),
                    content: content.clone(),
                    is_error: *is_error,
                }
            }
            ContentBlock::Thinking { thinking, signature } => KnownContentBlock::Thinking {
                thinking: thinking.clone(),
                signature: signature.clone(),
            },
            ContentBlock::Unknown(_) => return Err(()),
        })
    }
}

impl Serialize for ContentBlock {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        match KnownContentBlock::try_from(self) {
            Ok(known) => known.serialize(serializer),
            // Unknown keeps its original JSON object byte-for-byte.
            Err(()) => match self {
                ContentBlock::Unknown(raw) => raw.serialize(serializer),
                _ => unreachable!("only Unknown fails the known conversion"),
            },
        }
    }
}

impl<'de> Deserialize<'de> for ContentBlock {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = Value::deserialize(deserializer)?;
        if !raw.is_object() {
            return Err(serde::de::Error::custom("content block must be a JSON object"));
        }
        let kind = raw.get("type").and_then(Value::as_str);
        if kind.is_some_and(|kind| KNOWN_BLOCK_TYPES.contains(&kind)) {
            // A known type with a malformed body must fail loudly, not degrade into an
            // "unknown" block that later gets forwarded verbatim.
            let known: KnownContentBlock =
                serde_json::from_value(raw).map_err(serde::de::Error::custom)?;
            Ok(known.into())
        } else {
            Ok(ContentBlock::Unknown(raw))
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ImageSource {
    #[serde(rename = "type")]
    pub source_type: String,
    pub media_type: String,
    pub data: String,
}

/// Tool definition
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Tool {
    pub name: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    #[serde(default)]
    pub input_schema: Value,
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub tool_type: Option<String>,
}

/// Anthropic API response
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct AnthropicResponse {
    pub id: String,
    #[serde(rename = "type")]
    pub response_type: String,
    pub role: String,
    pub content: Vec<ResponseContent>,
    pub model: String,
    pub stop_reason: Option<String>,
    pub stop_sequence: Option<String>,
    pub usage: Usage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ResponseContent {
    Text {
        #[serde(rename = "type")]
        content_type: String,
        text: String,
    },
    ToolUse {
        #[serde(rename = "type")]
        content_type: String,
        id: String,
        name: String,
        input: Value,
    },
    Thinking {
        #[serde(rename = "type")]
        content_type: String,
        thinking: String,
        // Issue #90-B (ARB L4): NEXUS-synthesized provenance token (`nexus:v1:…`) or a
        // real Anthropic signature when passed through. Omitted when absent.
        #[serde(skip_serializing_if = "Option::is_none")]
        signature: Option<String>,
    },
    /// COR-07: any other Anthropic content block kept verbatim (`redacted_thinking`,
    /// `server_tool_use`, `web_search_tool_result`, …). Untagged and last, so it only
    /// catches blocks the typed variants above cannot represent.
    Other(Value),
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Usage {
    pub input_tokens: u32,
    pub output_tokens: u32,
    // Cache token fields (PHASE 1)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation_input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_read_input_tokens: Option<u32>,
    // Cache creation breakdown by TTL
    #[serde(skip_serializing_if = "Option::is_none")]
    pub cache_creation: Option<CacheCreation>,
    // Server tool usage
    #[serde(skip_serializing_if = "Option::is_none")]
    pub server_tool_use: Option<ServerToolUse>,
    // Service metadata
    #[serde(skip_serializing_if = "Option::is_none")]
    pub service_tier: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub speed: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub inference_geo: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub iterations: Option<u32>,
}

/// Cache creation breakdown by TTL (matches Anthropic API)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CacheCreation {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral_5m_input_tokens: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub ephemeral_1h_input_tokens: Option<u32>,
}

/// Server-side tool usage tracking (matches Anthropic API)
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ServerToolUse {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_search_requests: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub web_fetch_requests: Option<u32>,
}

/// Streaming event types
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum StreamEvent {
    #[serde(rename = "message_start")]
    MessageStart { message: MessageStartData },
    #[serde(rename = "content_block_start")]
    ContentBlockStart { index: usize, content_block: ContentBlockStart },
    #[serde(rename = "content_block_delta")]
    ContentBlockDelta { index: usize, delta: Delta },
    #[serde(rename = "content_block_stop")]
    ContentBlockStop { index: usize },
    #[serde(rename = "message_delta")]
    MessageDelta { delta: MessageDeltaData },
    #[serde(rename = "message_stop")]
    MessageStop,
    #[serde(rename = "ping")]
    Ping,
    #[serde(rename = "error")]
    Error { error: ErrorData },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageStartData {
    pub id: String,
    #[serde(rename = "type")]
    pub message_type: String,
    pub role: String,
    pub model: String,
    pub usage: Usage,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
pub enum ContentBlockStart {
    #[serde(rename = "text")]
    Text { text: String },
    #[serde(rename = "tool_use")]
    ToolUse { id: String, name: String },
    #[serde(rename = "thinking")]
    Thinking { thinking: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "type")]
#[allow(clippy::enum_variant_names)]
pub enum Delta {
    #[serde(rename = "text_delta")]
    TextDelta { text: String },
    #[serde(rename = "input_json_delta")]
    InputJsonDelta { partial_json: String },
    #[serde(rename = "thinking_delta")]
    ThinkingDelta { thinking: String },
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageDeltaData {
    pub stop_reason: Option<String>,
    pub stop_sequence: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub usage: Option<Usage>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ErrorData {
    #[serde(rename = "type")]
    pub error_type: String,
    pub message: String,
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn provider_tool_deserializes_without_input_schema() {
        let tool: Tool = serde_json::from_value(json!({
            "name": "web_search",
            "type": "web_search_20250305"
        }))
        .expect("provider tools do not require input_schema");

        assert_eq!(tool.name, "web_search");
        assert_eq!(tool.tool_type.as_deref(), Some("web_search_20250305"));
        assert!(tool.input_schema.is_null());
    }

    #[test]
    fn function_tool_deserializes_null_input_schema() {
        let tool: Tool = serde_json::from_value(json!({
            "name": "WebSearch",
            "input_schema": null
        }))
        .expect("null input_schema is accepted for the compatibility fallback");

        assert_eq!(tool.name, "WebSearch");
        assert_eq!(tool.tool_type, None);
        assert!(tool.input_schema.is_null());
    }
}
