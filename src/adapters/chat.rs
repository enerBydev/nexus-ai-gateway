//! OpenAI Chat Completions dialect knowledge (COR-07).
//!
//! Chat Completions is the dialect NEXUS has always spoken to NIM/vLLM/OpenRouter.
//! This module owns the parts of the mapping that are pure decisions (so they can be
//! unit-tested and reused by both the batch and streaming paths):
//!
//! - [`stop_reason`]: `finish_reason` (+ tool calls, + refusal) -> Anthropic stop reason.
//! - [`tool_choice_to_chat`]: Anthropic `tool_choice` -> OpenAI `tool_choice` and
//!   `parallel_tool_calls`.
//! - [`ChatContent`]: the assistant `content` field is a string *or* an array of
//!   parts in the wild; this parses both and collects annotations/refusal/audio.
//! - [`split_tool_result_content`]: the prototype for carrying images from a
//!   `tool_result` (they cannot live in a `tool` message) into a follow-up user
//!   message instead of dropping them.

use serde_json::Value;

use crate::adapters::AdapterLoss;
use crate::ir::{IrContent, IrToolResultContent};

/// Map an OpenAI Chat `finish_reason` (plus what the payload actually contained) to
/// an Anthropic `stop_reason`.
///
/// Priority is explicit and matches COR-19:
/// 1. `length` wins over everything: a truncated turn may carry a half-written tool
///    call, so CC must see `max_tokens` and continue instead of executing it.
/// 2. A refusal (`content_filter`, or a refusal message) becomes `refusal`.
/// 3. Any tool call means `tool_use`.
/// 4. Anything else is a completed turn (`end_turn`).
pub fn stop_reason(
    finish_reason: Option<&str>,
    has_tool_calls: bool,
    has_refusal: bool,
) -> Option<String> {
    if finish_reason == Some("length") {
        return Some("max_tokens".to_string());
    }
    if has_refusal || finish_reason == Some("content_filter") {
        return Some("refusal".to_string());
    }
    if has_tool_calls || matches!(finish_reason, Some("tool_calls" | "function_call")) {
        return Some("tool_use".to_string());
    }
    finish_reason.map(|_| "end_turn".to_string())
}

/// Result of translating an Anthropic `tool_choice`.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatToolChoice {
    /// OpenAI `tool_choice` value, or `None` when the destination should decide.
    pub tool_choice: Option<Value>,
    /// OpenAI `parallel_tool_calls`, set only when the client disabled parallelism.
    pub parallel_tool_calls: Option<bool>,
}

/// Translate Anthropic `tool_choice` into its OpenAI Chat equivalent.
///
/// | Anthropic | OpenAI |
/// |---|---|
/// | `{"type":"auto"}` | `"auto"` |
/// | `{"type":"any"}` | `"required"` |
/// | `{"type":"none"}` | `"none"` |
/// | `{"type":"tool","name":"X"}` | `{"type":"function","function":{"name":"X"}}` |
///
/// `disable_parallel_tool_use: true` becomes `parallel_tool_calls: false` in every
/// shape. Unknown shapes produce no tool_choice and one explicit loss.
pub fn tool_choice_to_chat(raw: &Value) -> (ChatToolChoice, Option<AdapterLoss>) {
    let Some(kind) = raw.get("type").and_then(Value::as_str) else {
        return (ChatToolChoice::default(), None);
    };
    let parallel_tool_calls = raw
        .get("disable_parallel_tool_use")
        .and_then(Value::as_bool)
        .filter(|disabled| *disabled)
        .map(|_| false);

    let tool_choice = match kind {
        "auto" => Some(Value::String("auto".to_string())),
        "any" => Some(Value::String("required".to_string())),
        "none" => Some(Value::String("none".to_string())),
        "tool" => raw
            .get("name")
            .and_then(Value::as_str)
            .map(|name| serde_json::json!({"type": "function", "function": {"name": name}})),
        _ => {
            return (
                ChatToolChoice::default(),
                Some(AdapterLoss::UnsupportedBlock { block_type: format!("tool_choice:{kind}") }),
            );
        }
    };

    (ChatToolChoice { tool_choice, parallel_tool_calls }, None)
}

/// Parsed assistant `content` from a Chat Completions response or stream delta.
///
/// The wire allows a plain string or an array of typed parts. Only the parts that
/// carry something Anthropic can express are kept here; everything else is counted
/// so the caller can report it.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatContent {
    /// Concatenated text of every text part.
    pub text: String,
    /// `url_citation` (and other) annotations attached to text parts, verbatim.
    pub annotations: Vec<Value>,
    /// Refusal text, when the model refused.
    pub refusal: Option<String>,
    /// Audio payload (never representable in Anthropic Messages).
    pub audio: Option<Value>,
    /// Number of parts whose type the adapter does not consume.
    pub unknown_parts: usize,
}

impl ChatContent {
    /// Parse a `content` value: `null`, a string, or an array of parts.
    pub fn from_value(value: &Value) -> Self {
        let mut parsed = ChatContent::default();
        match value {
            Value::Null => {}
            Value::String(text) => parsed.text.push_str(text),
            Value::Array(parts) => {
                for part in parts {
                    parsed.push_part(part);
                }
            }
            // A non-standard scalar: keep its textual form rather than dropping it.
            other => parsed.text.push_str(&other.to_string()),
        }
        parsed
    }

    fn push_part(&mut self, part: &Value) {
        match part.get("type").and_then(Value::as_str) {
            Some("text" | "output_text") => {
                if let Some(text) = part.get("text").and_then(Value::as_str) {
                    self.text.push_str(text);
                }
                if let Some(Value::Array(annotations)) = part.get("annotations") {
                    self.annotations.extend(annotations.iter().cloned());
                }
            }
            Some("refusal") => {
                let refusal = part.get("refusal").and_then(Value::as_str).unwrap_or_default();
                self.refusal.get_or_insert_with(String::new).push_str(refusal);
            }
            Some("audio") => self.audio = Some(part.clone()),
            _ => self.unknown_parts += 1,
        }
    }

    /// Did any part carry something?
    pub fn is_empty(&self) -> bool {
        self.text.is_empty()
            && self.annotations.is_empty()
            && self.refusal.as_ref().is_none_or(|r| r.is_empty())
            && self.audio.is_none()
            && self.unknown_parts == 0
    }
}

/// Result of splitting a `tool_result` for a text-only Chat `tool` message.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ToolResultSplit {
    /// Text carried by the `tool` message.
    pub tool_text: String,
    /// Image parts that must go into a follow-up user message (Chat tool messages
    /// are text-only).
    pub followup_parts: Vec<crate::models::openai::ContentPart>,
    /// Everything that could not be carried.
    pub losses: Vec<AdapterLoss>,
}

/// Prototype: split a structured `tool_result` into the text a Chat `tool` message
/// can carry and the image parts that need a follow-up user message.
///
/// This is deliberately pure: wiring it into the request path needs a per-model
/// vision capability flag, because a text-only model rejects image parts. Until
/// that flag exists, the live path keeps the conservative text-only lowering while
/// this function proves (and tests) that the image is not inherently lost.
pub fn split_tool_result_content(content: &IrToolResultContent) -> ToolResultSplit {
    let mut split = ToolResultSplit::default();
    match content {
        IrToolResultContent::Text(text) => split.tool_text.push_str(text),
        IrToolResultContent::Blocks(blocks) => {
            let mut texts = Vec::new();
            for block in blocks {
                match block {
                    IrContent::Text { text, .. } => texts.push(text.clone()),
                    IrContent::Image { source } => {
                        split.followup_parts.push(crate::models::openai::ContentPart::ImageUrl {
                            image_url: crate::models::openai::ImageUrl {
                                url: format!("data:{};base64,{}", source.media_type, source.data),
                            },
                        });
                    }
                    other => split.losses.push(AdapterLoss::ToolResultBlock {
                        block_type: other.kind().to_string(),
                    }),
                }
            }
            split.tool_text.push_str(&texts.join("\n"));
        }
    }
    split
}

/// Result of lowering a block the IR keeps verbatim (document, server tool result,
/// redacted thinking) into Chat Completions parts.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ChatUnknownLowering {
    /// Content parts that carry the block's readable information.
    pub parts: Vec<crate::models::openai::ContentPart>,
    /// Everything that could not be carried.
    pub losses: Vec<AdapterLoss>,
}

/// Prototype: lower an unknown/future Anthropic block into Chat Completions parts.
///
/// - `document` -> a `file` part (base64) or text (text/content sources).
/// - server-tool results -> a readable text note.
/// - `redacted_thinking` -> explicit loss (opaque Anthropic state).
///
/// Like [`split_tool_result_content`] this is pure and not wired yet: a `file` part
/// is accepted by OpenAI but not by every NIM model, so the caller needs a
/// per-dialect capability decision before forwarding it.
pub fn lower_unknown_block(raw: &Value) -> ChatUnknownLowering {
    use crate::models::openai::{ContentPart, FileData};
    let mut out = ChatUnknownLowering::default();
    let block_type = raw.get("type").and_then(Value::as_str).unwrap_or("unknown");
    match block_type {
        "document" => {
            let title = raw.get("title").and_then(Value::as_str).unwrap_or("document");
            match raw.get("source") {
                Some(source) => match source.get("type").and_then(Value::as_str) {
                    Some("base64") => {
                        let media_type = source
                            .get("media_type")
                            .and_then(Value::as_str)
                            .unwrap_or("application/pdf");
                        let data = source.get("data").and_then(Value::as_str).unwrap_or_default();
                        out.parts.push(ContentPart::File {
                            file: FileData {
                                filename: Some(title.to_string()),
                                file_data: Some(format!("data:{media_type};base64,{data}")),
                                file_id: None,
                            },
                        });
                    }
                    Some("text") => {
                        let text = source.get("data").and_then(Value::as_str).unwrap_or_default();
                        out.parts.push(ContentPart::Text { text: format!("{title}\n\n{text}") });
                    }
                    Some("content") => {
                        if let Some(Value::Array(blocks)) = source.get("content") {
                            for block in blocks {
                                match block.get("text").and_then(Value::as_str) {
                                    Some(text) => {
                                        out.parts.push(ContentPart::Text { text: text.to_string() })
                                    }
                                    None => out.losses.push(AdapterLoss::UnsupportedBlock {
                                        block_type: "document:content_block".to_string(),
                                    }),
                                }
                            }
                        }
                    }
                    Some("url") => {
                        let url = source.get("url").and_then(Value::as_str).unwrap_or_default();
                        out.parts
                            .push(ContentPart::Text { text: format!("[document URL: {url}]") });
                        out.losses.push(AdapterLoss::UnsupportedBlock {
                            block_type: "document:url".to_string(),
                        });
                    }
                    other => out.losses.push(AdapterLoss::UnsupportedBlock {
                        block_type: format!("document:{}", other.unwrap_or("unknown")),
                    }),
                },
                None => out.losses.push(AdapterLoss::UnsupportedBlock {
                    block_type: "document:no_source".to_string(),
                }),
            }
        }
        "redacted_thinking" => out.losses.push(AdapterLoss::RedactedThinking),
        "server_tool_use" => {
            let name = raw.get("name").and_then(Value::as_str).unwrap_or("server_tool");
            out.parts.push(ContentPart::Text { text: format!("[server tool use: {name}]") });
            out.losses.push(AdapterLoss::ServerTool { block_type: block_type.to_string() });
        }
        "web_search_tool_result" | "web_fetch_tool_result" | "code_execution_tool_result" => {
            out.parts.push(ContentPart::Text {
                text: crate::adapters::server_tool_result_note(block_type, raw),
            });
            out.losses.push(AdapterLoss::ServerTool { block_type: block_type.to_string() });
            out.losses.push(AdapterLoss::ServerToolEncryptedContent);
        }
        _ => out.losses.push(AdapterLoss::UnsupportedBlock { block_type: block_type.to_string() }),
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn stop_reason_priority_is_explicit() {
        // Truncation wins over a half-written tool call (COR-19).
        assert_eq!(stop_reason(Some("length"), true, false).as_deref(), Some("max_tokens"));
        // Refusal wins over a tool call: the turn was filtered.
        assert_eq!(stop_reason(Some("content_filter"), true, false).as_deref(), Some("refusal"));
        assert_eq!(stop_reason(Some("stop"), false, true).as_deref(), Some("refusal"));
        // Tool calls.
        assert_eq!(stop_reason(Some("tool_calls"), true, false).as_deref(), Some("tool_use"));
        assert_eq!(stop_reason(Some("stop"), true, false).as_deref(), Some("tool_use"));
        assert_eq!(stop_reason(None, true, false).as_deref(), Some("tool_use"));
        // Legacy function_call reason without parsed calls still means tool_use.
        assert_eq!(stop_reason(Some("function_call"), false, false).as_deref(), Some("tool_use"));
        // Plain completion.
        assert_eq!(stop_reason(Some("stop"), false, false).as_deref(), Some("end_turn"));
        assert_eq!(stop_reason(None, false, false), None);
    }

    #[test]
    fn tool_choice_translates_every_anthropic_shape() {
        let cases = [
            (json!({"type": "auto"}), json!("auto")),
            (json!({"type": "any"}), json!("required")),
            (json!({"type": "none"}), json!("none")),
            (
                json!({"type": "tool", "name": "Bash"}),
                json!({"type": "function", "function": {"name": "Bash"}}),
            ),
        ];
        for (raw, expected) in cases {
            let (choice, loss) = tool_choice_to_chat(&raw);
            assert_eq!(choice.tool_choice, Some(expected), "raw={raw}");
            assert_eq!(loss, None);
            assert_eq!(choice.parallel_tool_calls, None);
        }
    }

    #[test]
    fn disable_parallel_tool_use_becomes_parallel_tool_calls_false() {
        let (choice, loss) =
            tool_choice_to_chat(&json!({"type": "auto", "disable_parallel_tool_use": true}));
        assert_eq!(choice.parallel_tool_calls, Some(false));
        assert_eq!(loss, None);

        // false is the OpenAI default: do not emit it.
        let (choice, _) =
            tool_choice_to_chat(&json!({"type": "auto", "disable_parallel_tool_use": false}));
        assert_eq!(choice.parallel_tool_calls, None);
    }

    #[test]
    fn unknown_tool_choice_is_an_explicit_loss() {
        let (choice, loss) = tool_choice_to_chat(&json!({"type": "some_future_mode"}));
        assert_eq!(choice, ChatToolChoice::default());
        assert!(matches!(loss, Some(AdapterLoss::UnsupportedBlock { .. })));
    }

    #[test]
    fn content_parses_a_plain_string() {
        let content = ChatContent::from_value(&json!("hello"));
        assert_eq!(content.text, "hello");
        assert!(content.annotations.is_empty());
    }

    #[test]
    fn content_parses_text_parts_and_collects_annotations() {
        let content = ChatContent::from_value(&json!([
            {"type": "text", "text": "see "},
            {"type": "text", "text": "here", "annotations": [{"type": "url_citation", "url": "https://x"}]}
        ]));
        assert_eq!(content.text, "see here");
        assert_eq!(content.annotations.len(), 1);
        assert_eq!(content.annotations[0]["url"], "https://x");
    }

    #[test]
    fn content_keeps_refusal_and_audio_apart() {
        let content = ChatContent::from_value(&json!([
            {"type": "refusal", "refusal": "I cannot help with that"},
            {"type": "audio", "audio": {"id": "a1"}},
            {"type": "text", "text": "tail"}
        ]));
        assert_eq!(content.refusal.as_deref(), Some("I cannot help with that"));
        assert!(content.audio.is_some());
        assert_eq!(content.text, "tail");
        assert_eq!(content.unknown_parts, 0);
    }

    #[test]
    fn content_counts_unknown_parts() {
        let content =
            ChatContent::from_value(&json!([{"type": "image_url"}, {"type": "text", "text": "x"}]));
        assert_eq!(content.unknown_parts, 1);
        assert_eq!(content.text, "x");
    }

    #[test]
    fn document_base64_lowers_to_a_file_part() {
        let out = lower_unknown_block(&json!({
            "type": "document",
            "title": "report.pdf",
            "source": {"type": "base64", "media_type": "application/pdf", "data": "JVBERi0="}
        }));
        assert_eq!(out.losses, vec![]);
        assert_eq!(out.parts.len(), 1);
        match &out.parts[0] {
            crate::models::openai::ContentPart::File { file } => {
                assert_eq!(file.filename.as_deref(), Some("report.pdf"));
                assert_eq!(file.file_data.as_deref(), Some("data:application/pdf;base64,JVBERi0="));
            }
            other => panic!("expected file part, got {other:?}"),
        }
    }

    #[test]
    fn document_text_lowers_to_text() {
        let out = lower_unknown_block(&json!({
            "type": "document",
            "title": "notes.txt",
            "source": {"type": "text", "media_type": "text/plain", "data": "body"}
        }));
        assert_eq!(out.losses, vec![]);
        assert_eq!(
            out.parts,
            vec![crate::models::openai::ContentPart::Text {
                text: "notes.txt\n\nbody".to_string()
            }]
        );
    }

    #[test]
    fn server_tool_result_lowers_to_note_with_explicit_losses() {
        let out = lower_unknown_block(&json!({
            "type": "web_search_tool_result",
            "tool_use_id": "srvtoolu_1",
            "content": [{"type": "web_search_result", "title": "Doc", "url": "https://e.com"}]
        }));
        assert_eq!(out.parts.len(), 1);
        assert!(matches!(
            &out.parts[0],
            crate::models::openai::ContentPart::Text { text } if text.contains("https://e.com")
        ));
        assert!(out.losses.contains(&AdapterLoss::ServerToolEncryptedContent));
    }

    #[test]
    fn redacted_thinking_is_an_explicit_loss() {
        let out = lower_unknown_block(&json!({"type": "redacted_thinking", "data": "opaque"}));
        assert!(out.parts.is_empty());
        assert_eq!(out.losses, vec![AdapterLoss::RedactedThinking]);
    }

    #[test]
    fn tool_result_split_moves_images_to_the_followup() {
        let split = split_tool_result_content(&IrToolResultContent::Blocks(vec![
            IrContent::Text { text: "console output".to_string(), cache_control: None },
            IrContent::Image {
                source: crate::ir::IrImageSource {
                    source_type: "base64".to_string(),
                    media_type: "image/png".to_string(),
                    data: "aW1n".to_string(),
                },
            },
            IrContent::Unknown(json!({"type": "custom_future_block"})),
        ]));
        assert_eq!(split.tool_text, "console output");
        assert_eq!(split.followup_parts.len(), 1);
        assert_eq!(split.losses.len(), 1, "only the unknown block is lost");
        assert!(matches!(
            &split.losses[0],
            AdapterLoss::ToolResultBlock { block_type } if block_type == "custom_future_block"
        ));
    }
}
