//! OpenAI Responses API dialect adapter (COR-07).
//!
//! The Responses API (`/v1/responses`) is a different dialect from Chat Completions:
//! a flat list of typed input/output *items* instead of role messages, named SSE
//! events instead of anonymous chunks, and built-in server tools as first-class
//! items. This module is a complete, pure prototype of the three mappings NEXUS
//! would need to speak it to an upstream:
//!
//! - [`request_from_ir`]: Anthropic request (via the canonical IR) -> Responses body.
//! - [`response_to_anthropic`]: Responses JSON -> Anthropic Messages response.
//! - [`ResponsesStreamTranslator`]: Responses SSE -> Anthropic SSE.
//!
//! It is deliberately not wired to the proxy yet: routing needs an
//! `UpstreamType::OpenAIResponses` (provider front) and a `/v1/responses` URL. The
//! adapter is pure and fully golden-tested so that wiring is a mechanical change.

// Documented suppression for the whole prototype: every item here is reachable from
// the golden tests but nothing calls it from the live path. Removing the allow is the
// acceptance criterion of the wiring change (see design/COR-07-convergence.md).
#![allow(dead_code)]

use serde_json::{json, Value};

use crate::adapters::AdapterLoss;
use crate::ir::{IrContent, IrMessageContent, IrRequest, IrRole, IrToolResultContent, IrUsage};
use crate::models::anthropic;
use crate::reasoning::signature::{signature_for_mode, SignatureMode};

// ═══════════════════════════════════════════════════════════════════════════════
// Vocabulary classification (drives the exhaustiveness tests in adapters::mod)
// ═══════════════════════════════════════════════════════════════════════════════

/// What the adapter does with a Responses input item type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InputItemDisposition {
    /// Mapped field for field.
    Consumed,
    /// Mapped to a text note / approximation.
    Approximated,
    /// Deliberately not forwarded, with a documented reason.
    ExplicitlyIgnored,
    /// Not part of the documented vocabulary the adapter knows.
    Unknown,
}

/// What the adapter does with a Responses output item type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputItemDisposition {
    Consumed,
    Approximated,
    ExplicitlyIgnored,
    Unknown,
}

/// What the streaming translator does with a Responses SSE event.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventDisposition {
    /// Produces one or more Anthropic events.
    Consumed,
    /// Recognized and deliberately produces nothing.
    Ignored,
    Unknown,
}

/// Classify a Responses input item type.
pub fn classify_input_item(item: &str) -> InputItemDisposition {
    use InputItemDisposition::*;
    match item {
        "message" | "function_call" | "function_call_output" | "reasoning" => Consumed,
        "web_search_call"
        | "file_search_call"
        | "code_interpreter_call"
        | "computer_call"
        | "computer_call_output"
        | "image_generation_call"
        | "mcp_call"
        | "mcp_approval_request"
        | "mcp_approval_response"
        | "local_shell_call"
        | "local_shell_call_output"
        | "custom_tool_call"
        | "custom_tool_call_output" => Approximated,
        "item_reference" => ExplicitlyIgnored,
        _ => Unknown,
    }
}

/// Classify a Responses output item type.
pub fn classify_output_item(item: &str) -> OutputItemDisposition {
    use OutputItemDisposition::*;
    match item {
        "message" | "function_call" | "reasoning" => Consumed,
        "web_search_call" | "code_interpreter_call" => Approximated,
        "file_search_call"
        | "computer_call"
        | "image_generation_call"
        | "mcp_call"
        | "mcp_list_tools"
        | "mcp_approval_request"
        | "local_shell_call"
        | "custom_tool_call" => ExplicitlyIgnored,
        _ => Unknown,
    }
}

/// Classify a Responses SSE event name.
pub fn classify_event(event: &str) -> EventDisposition {
    use EventDisposition::*;
    match event {
        "response.created"
        | "response.output_item.added"
        | "response.output_item.done"
        | "response.content_part.added"
        | "response.output_text.delta"
        | "response.refusal.delta"
        | "response.function_call_arguments.delta"
        | "response.function_call_arguments.done"
        | "response.reasoning_summary_text.delta"
        | "response.reasoning_text.delta"
        | "response.completed"
        | "response.incomplete"
        | "response.failed"
        | "error" => Consumed,
        "response.in_progress"
        | "response.queued"
        | "response.content_part.done"
        | "response.output_text.done"
        | "response.output_text.annotation.added"
        | "response.refusal.done"
        | "response.reasoning_summary_part.added"
        | "response.reasoning_summary_part.done"
        | "response.reasoning_summary_text.done"
        | "response.reasoning_text.done"
        | "response.web_search_call.in_progress"
        | "response.web_search_call.searching"
        | "response.web_search_call.completed"
        | "response.file_search_call.in_progress"
        | "response.file_search_call.searching"
        | "response.file_search_call.completed"
        | "response.code_interpreter_call.in_progress"
        | "response.code_interpreter_call.interpreting"
        | "response.code_interpreter_call.completed"
        | "response.code_interpreter_call_code.delta"
        | "response.code_interpreter_call_code.done"
        | "response.image_generation_call.completed"
        | "response.image_generation_call.partial_image"
        | "response.mcp_call.in_progress"
        | "response.mcp_call.completed"
        | "response.mcp_list_tools.completed"
        | "response.custom_tool_call_input.delta"
        | "response.custom_tool_call_input.done" => Ignored,
        _ => Unknown,
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Request: Anthropic IR -> Responses
// ═══════════════════════════════════════════════════════════════════════════════

/// Per-request Responses options resolved by the caller (model routing, reasoning
/// activation, streaming).
#[derive(Debug, Clone, Default)]
pub struct ResponsesRequestOptions {
    /// Upstream model id.
    pub model: String,
    /// `store`: keep the response server-side. NEXUS is stateless by default.
    pub store: bool,
    /// `stream`.
    pub stream: bool,
    /// `reasoning.effort`, when the target has an exact capability entry.
    pub reasoning_effort: Option<String>,
    /// `reasoning.summary` (`"auto"` requests a summary).
    pub reasoning_summary: Option<String>,
}

/// Lower an Anthropic request to a Responses API body.
///
/// The mapping is item-by-item and order-preserving: text/images stay messages,
/// `tool_use` becomes `function_call`, `tool_result` becomes `function_call_output`
/// (images included), and blocks with no input item are lowered to text notes with
/// an explicit loss.
pub fn request_from_ir(
    ir: &IrRequest,
    opts: &ResponsesRequestOptions,
) -> (Value, Vec<AdapterLoss>) {
    let mut losses = Vec::new();
    let mut body = serde_json::Map::new();
    body.insert("model".to_string(), json!(opts.model));
    if !opts.store {
        body.insert("store".to_string(), json!(false));
    }
    if opts.stream {
        body.insert("stream".to_string(), json!(true));
    }
    if ir.max_tokens > 0 {
        body.insert("max_output_tokens".to_string(), json!(ir.max_tokens));
    }
    if let Some(temperature) = ir.temperature {
        body.insert("temperature".to_string(), json!(temperature));
    }
    if let Some(top_p) = ir.top_p {
        body.insert("top_p".to_string(), json!(top_p));
    }
    if ir.top_k.is_some() {
        losses.push(AdapterLoss::TopK);
    }
    if ir.stop_sequences.is_some() {
        losses.push(AdapterLoss::StopSequences);
    }
    if let Some(metadata) = ir.metadata.as_ref().filter(|m| !m.is_null()) {
        body.insert("metadata".to_string(), metadata.clone());
    }

    // System blocks collapse into `instructions`; cache breakpoints have no
    // Responses equivalent.
    if let Some(system) = &ir.system {
        let (text, had_cache) = match system {
            crate::ir::IrSystem::Single(text) => (text.clone(), false),
            crate::ir::IrSystem::Blocks(blocks) => (
                blocks.iter().map(|b| b.text.clone()).collect::<Vec<_>>().join("\n\n"),
                blocks.iter().any(|b| b.cache_control.is_some()),
            ),
        };
        body.insert("instructions".to_string(), json!(text));
        if had_cache {
            losses.push(AdapterLoss::CacheControl);
        }
    }

    // Messages become input items.
    let mut input: Vec<Value> = Vec::new();
    for message in &ir.messages {
        lower_message(message, &mut input, &mut losses);
    }
    body.insert("input".to_string(), Value::Array(input));

    // Tools: flat function tools plus the built-ins Responses actually has.
    if let Some(tools) = &ir.tools {
        let mut lowered = Vec::new();
        for tool in tools {
            if let Some(value) = lower_tool(tool, &mut losses) {
                lowered.push(value);
            }
        }
        if !lowered.is_empty() {
            body.insert("tools".to_string(), Value::Array(lowered));
        }
    }

    // tool_choice + parallel_tool_calls.
    if let Some(raw) = ir.extra.get("tool_choice") {
        if let Some(kind) = raw.get("type").and_then(Value::as_str) {
            let choice = match kind {
                "auto" => Some(json!("auto")),
                "any" => Some(json!("required")),
                "none" => Some(json!("none")),
                "tool" => raw
                    .get("name")
                    .and_then(Value::as_str)
                    .map(|name| json!({"type": "function", "name": name})),
                other => {
                    losses.push(AdapterLoss::UnsupportedBlock {
                        block_type: format!("tool_choice:{other}"),
                    });
                    None
                }
            };
            if let Some(choice) = choice {
                body.insert("tool_choice".to_string(), choice);
            }
            if raw.get("disable_parallel_tool_use").and_then(Value::as_bool) == Some(true) {
                body.insert("parallel_tool_calls".to_string(), json!(false));
            }
        }
    }

    // Reasoning: effort/summary only; an Anthropic budget cannot be carried exactly.
    let thinking_requested = ir.extra.get("thinking").is_some_and(|t| !t.is_null());
    let has_reasoning = opts.reasoning_effort.is_some() || opts.reasoning_summary.is_some();
    if has_reasoning {
        let mut reasoning = serde_json::Map::new();
        if let Some(effort) = &opts.reasoning_effort {
            reasoning.insert("effort".to_string(), json!(effort));
        }
        if let Some(summary) = &opts.reasoning_summary {
            reasoning.insert("summary".to_string(), json!(summary));
        }
        body.insert("reasoning".to_string(), Value::Object(reasoning));
    } else if thinking_requested {
        losses.push(AdapterLoss::UnsupportedBlock { block_type: "thinking.config".into() });
    }

    // Structured output: output_config.format -> text.format.
    if let Some(format) = ir
        .extra
        .get("output_config")
        .and_then(|c| c.get("format"))
        .filter(|f| f.get("type").and_then(Value::as_str) == Some("json_schema"))
    {
        if let Some(schema) = format.get("schema") {
            let name = format.get("name").and_then(Value::as_str).unwrap_or("structured_output");
            body.insert(
                "text".to_string(),
                json!({"format": {"type": "json_schema", "name": name, "schema": schema, "strict": true}}),
            );
        }
    }

    if ir.extra.get("context_management").is_some() {
        losses.push(AdapterLoss::ContextManagement);
    }

    (Value::Object(body), losses)
}

/// Role of a message content part: assistant history replays as `output_text`,
/// everything else as `input_text`.
fn is_assistant(role: &IrRole) -> bool {
    matches!(role, IrRole::Assistant)
}

fn text_part(text: &str, role: &IrRole) -> Value {
    if is_assistant(role) {
        json!({"type": "output_text", "text": text})
    } else {
        json!({"type": "input_text", "text": text})
    }
}

/// Flush an accumulated message item (if it has parts) into the input list.
fn flush_message(input: &mut Vec<Value>, role: &IrRole, parts: &mut Vec<Value>) {
    if parts.is_empty() {
        return;
    }
    input.push(json!({
        "type": "message",
        "role": role.as_wire(),
        "content": std::mem::take(parts),
    }));
}

fn lower_message(
    message: &crate::ir::IrMessage,
    input: &mut Vec<Value>,
    losses: &mut Vec<AdapterLoss>,
) {
    // Responses only accepts these roles on a message item; anything else is kept
    // as user content with an explicit loss rather than sent as an invalid role.
    let role = match &message.role {
        IrRole::Other(role)
            if !matches!(role.as_str(), "system" | "developer" | "user" | "assistant") =>
        {
            losses.push(AdapterLoss::UnsupportedBlock { block_type: format!("role:{role}") });
            &IrRole::User
        }
        other => other,
    };
    let mut parts: Vec<Value> = Vec::new();
    match &message.content {
        IrMessageContent::Text(text) => {
            parts.push(text_part(text, role));
            flush_message(input, role, &mut parts);
        }
        IrMessageContent::Blocks(blocks) => {
            for block in blocks {
                match block {
                    IrContent::Text { text, cache_control } => {
                        if cache_control.is_some() {
                            losses.push(AdapterLoss::CacheControl);
                        }
                        parts.push(text_part(text, role));
                    }
                    IrContent::Image { source } => {
                        parts.push(json!({
                            "type": "input_image",
                            "image_url": format!("data:{};base64,{}", source.media_type, source.data),
                        }));
                    }
                    IrContent::Thinking { thinking, signature } => {
                        if !thinking.is_empty() {
                            parts.push(text_part(
                                &format!("<previous_reasoning>\n{thinking}\n</previous_reasoning>"),
                                role,
                            ));
                        }
                        if signature.is_some() {
                            losses.push(AdapterLoss::ThinkingSignature);
                        }
                    }
                    IrContent::ToolUse { id, name, input: args } => {
                        flush_message(input, role, &mut parts);
                        input.push(json!({
                            "type": "function_call",
                            "call_id": crate::tool_id::sanitize_tool_id(id, 0),
                            "name": name,
                            "arguments": serde_json::to_string(args).unwrap_or_default(),
                        }));
                    }
                    IrContent::ToolResult { tool_use_id, content, is_error } => {
                        flush_message(input, role, &mut parts);
                        input.push(lower_tool_result(tool_use_id, content, *is_error, losses));
                    }
                    IrContent::Unknown(raw) => {
                        lower_unknown_block(raw, role, &mut parts, losses);
                    }
                }
            }
            flush_message(input, role, &mut parts);
        }
    }
}

/// `tool_result` -> `function_call_output`. Text and images are both representable
/// (Responses output content accepts `input_text` and `input_image` parts).
fn lower_tool_result(
    tool_use_id: &str,
    content: &IrToolResultContent,
    is_error: Option<bool>,
    losses: &mut Vec<AdapterLoss>,
) -> Value {
    if is_error.is_some() {
        losses.push(AdapterLoss::ToolResultIsError);
    }
    let output = match content {
        IrToolResultContent::Text(text) => json!(text),
        IrToolResultContent::Blocks(blocks) => {
            let mut parts = Vec::new();
            for block in blocks {
                match block {
                    IrContent::Text { text, cache_control } => {
                        if cache_control.is_some() {
                            losses.push(AdapterLoss::CacheControl);
                        }
                        parts.push(json!({"type": "input_text", "text": text}));
                    }
                    IrContent::Image { source } => parts.push(json!({
                        "type": "input_image",
                        "image_url": format!("data:{};base64,{}", source.media_type, source.data),
                    })),
                    other => losses.push(AdapterLoss::ToolResultBlock {
                        block_type: other.kind().to_string(),
                    }),
                }
            }
            Value::Array(parts)
        }
    };
    json!({
        "type": "function_call_output",
        "call_id": crate::tool_id::sanitize_tool_id(tool_use_id, 0),
        "output": output,
    })
}

/// Lower a block the IR kept verbatim (document, redacted thinking, server tools).
/// Anything that carries user-visible information becomes a text note; everything
/// else is reported and skipped.
fn lower_unknown_block(
    raw: &Value,
    role: &IrRole,
    parts: &mut Vec<Value>,
    losses: &mut Vec<AdapterLoss>,
) {
    let block_type = raw.get("type").and_then(Value::as_str).unwrap_or("unknown");
    match block_type {
        "document" => lower_document(raw, role, parts, losses),
        "redacted_thinking" => losses.push(AdapterLoss::RedactedThinking),
        "server_tool_use" => {
            let name = raw.get("name").and_then(Value::as_str).unwrap_or("server_tool");
            parts.push(text_part(&format!("[server tool use: {name}]"), role));
            losses.push(AdapterLoss::ServerTool { block_type: block_type.to_string() });
        }
        "web_search_tool_result"
        | "web_fetch_tool_result"
        | "code_execution_tool_result"
        | "bash_code_execution_tool_result"
        | "text_editor_code_execution_tool_result" => {
            let note = crate::adapters::server_tool_result_note(block_type, raw);
            parts.push(text_part(&note, role));
            losses.push(AdapterLoss::ServerTool { block_type: block_type.to_string() });
            losses.push(AdapterLoss::ServerToolEncryptedContent);
        }
        _ => losses.push(AdapterLoss::UnsupportedBlock { block_type: block_type.to_string() }),
    }
}

/// Anthropic `document` block -> `input_file` (base64 PDF) or `input_text` (text /
/// content documents). A URL source cannot be fetched here and is kept as a note.
fn lower_document(
    raw: &Value,
    role: &IrRole,
    parts: &mut Vec<Value>,
    losses: &mut Vec<AdapterLoss>,
) {
    let title = raw.get("title").and_then(Value::as_str).unwrap_or("document");
    let Some(source) = raw.get("source") else {
        losses.push(AdapterLoss::UnsupportedBlock { block_type: "document:no_source".into() });
        return;
    };
    match source.get("type").and_then(Value::as_str) {
        Some("base64") => {
            let media_type =
                source.get("media_type").and_then(Value::as_str).unwrap_or("application/pdf");
            let data = source.get("data").and_then(Value::as_str).unwrap_or_default();
            parts.push(json!({
                "type": "input_file",
                "filename": title,
                "file_data": format!("data:{media_type};base64,{data}"),
            }));
        }
        Some("text") => {
            let text = source.get("data").and_then(Value::as_str).unwrap_or_default();
            parts.push(text_part(&format!("{title}\n\n{text}"), role));
        }
        Some("content") => {
            if let Some(Value::Array(blocks)) = source.get("content") {
                for block in blocks {
                    if let Some(text) = block.get("text").and_then(Value::as_str) {
                        parts.push(text_part(text, role));
                    } else {
                        losses.push(AdapterLoss::UnsupportedBlock {
                            block_type: "document:content_block".into(),
                        });
                    }
                }
            }
        }
        Some("url") => {
            let url = source.get("url").and_then(Value::as_str).unwrap_or_default();
            parts.push(text_part(&format!("[document URL: {url}]"), role));
            losses.push(AdapterLoss::UnsupportedBlock { block_type: "document:url".into() });
        }
        other => losses.push(AdapterLoss::UnsupportedBlock {
            block_type: format!("document:{}", other.unwrap_or("unknown")),
        }),
    }
}

/// Anthropic tool -> Responses tool (flat function tool or a built-in).
fn lower_tool(tool: &crate::ir::IrTool, losses: &mut Vec<AdapterLoss>) -> Option<Value> {
    match tool.tool_type.as_deref() {
        Some("BatchTool") => None,
        None | Some("function") => {
            let parameters = if tool.input_schema.is_null() {
                json!({"type": "object", "properties": {}})
            } else {
                tool.input_schema.clone()
            };
            let mut value = json!({
                "type": "function",
                "name": tool.name,
                "parameters": parameters,
                "strict": false,
            });
            if let Some(description) = &tool.description {
                value["description"] = json!(description);
            }
            Some(value)
        }
        Some(kind) if kind.starts_with("web_search") => Some(json!({"type": "web_search"})),
        Some(kind) => {
            losses.push(AdapterLoss::UnsupportedBlock { block_type: format!("tool:{kind}") });
            None
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Response: Responses -> Anthropic
// ═══════════════════════════════════════════════════════════════════════════════

/// A Responses body could not be adapted into a valid Anthropic response.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ResponsesError {
    /// A required field is missing or has the wrong shape.
    Malformed(&'static str),
    /// A function call returned arguments that are not JSON.
    InvalidToolArguments { tool: String },
}

impl std::fmt::Display for ResponsesError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ResponsesError::Malformed(what) => write!(f, "malformed Responses payload: {what}"),
            ResponsesError::InvalidToolArguments { tool } => {
                write!(f, "tool call '{tool}' returned invalid JSON arguments")
            }
        }
    }
}

/// Map a Responses terminal status (+ what the output contained) to an Anthropic
/// stop reason.
pub fn stop_reason(
    status: Option<&str>,
    incomplete_reason: Option<&str>,
    has_tool_calls: bool,
    has_refusal: bool,
) -> Option<String> {
    match incomplete_reason {
        Some("max_output_tokens") => return Some("max_tokens".to_string()),
        Some("content_filter") => return Some("refusal".to_string()),
        _ => {}
    }
    if has_refusal {
        return Some("refusal".to_string());
    }
    if has_tool_calls {
        return Some("tool_use".to_string());
    }
    match status {
        Some("completed") => Some("end_turn".to_string()),
        Some("failed") | Some("cancelled") => None,
        // Unknown or absent status: a completed turn is the safe default only if
        // actual content exists; the caller decides.
        _ => None,
    }
}

/// Convert Responses `usage` into the IR's Anthropic-shaped accounting.
pub fn usage_from_responses(usage: &Value) -> IrUsage {
    let input = usage.get("input_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
    let output = usage.get("output_tokens").and_then(Value::as_u64).unwrap_or(0) as u32;
    let cached = usage
        .get("input_tokens_details")
        .and_then(|d| d.get("cached_tokens"))
        .and_then(Value::as_u64)
        .unwrap_or(0)
        .min(input as u64) as u32;
    IrUsage {
        input_tokens: input.saturating_sub(cached),
        output_tokens: output,
        cache_read_input_tokens: Some(cached),
        cache_creation_input_tokens: Some(0),
        ..Default::default()
    }
}

/// Convert a completed Responses body into an Anthropic Messages response.
pub fn response_to_anthropic(
    body: &Value,
    original_model: &str,
    signature_mode: SignatureMode,
) -> Result<(anthropic::AnthropicResponse, Vec<AdapterLoss>), ResponsesError> {
    let mut losses = Vec::new();
    let id = body.get("id").and_then(Value::as_str).unwrap_or("msg_nexus").to_string();
    let output = body
        .get("output")
        .and_then(Value::as_array)
        .ok_or(ResponsesError::Malformed("missing output array"))?;

    let mut content: Vec<anthropic::ResponseContent> = Vec::new();
    let mut annotations: Vec<Value> = Vec::new();
    let mut web_search_items: Vec<Value> = Vec::new();
    let mut has_tool_calls = false;
    let mut has_refusal = false;

    for item in output {
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("unknown");
        match item_type {
            "message" => {
                if let Some(parts) = item.get("content").and_then(Value::as_array) {
                    for part in parts {
                        match part.get("type").and_then(Value::as_str) {
                            Some("output_text") => {
                                if let Some(text) = part.get("text").and_then(Value::as_str) {
                                    if !text.is_empty() {
                                        content.push(anthropic::ResponseContent::Text {
                                            content_type: "text".to_string(),
                                            text: text.to_string(),
                                        });
                                    }
                                }
                                if let Some(Value::Array(found)) = part.get("annotations") {
                                    annotations.extend(found.iter().cloned());
                                }
                            }
                            Some("refusal") => {
                                has_refusal = true;
                                if let Some(refusal) = part.get("refusal").and_then(Value::as_str) {
                                    content.push(anthropic::ResponseContent::Text {
                                        content_type: "text".to_string(),
                                        text: refusal.to_string(),
                                    });
                                }
                            }
                            other => losses.push(AdapterLoss::UnsupportedBlock {
                                block_type: format!("message_part:{}", other.unwrap_or("unknown")),
                            }),
                        }
                    }
                }
            }
            "function_call" => {
                has_tool_calls = true;
                let name = item.get("name").and_then(Value::as_str).unwrap_or_default();
                let raw_args = item.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                let input: Value = if raw_args.trim().is_empty() {
                    json!({})
                } else {
                    serde_json::from_str(raw_args).map_err(|_| {
                        ResponsesError::InvalidToolArguments { tool: name.to_string() }
                    })?
                };
                let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or_default();
                content.push(anthropic::ResponseContent::ToolUse {
                    content_type: "tool_use".to_string(),
                    id: crate::tool_id::sanitize_tool_id(call_id, content.len()),
                    name: name.to_string(),
                    input,
                });
            }
            "reasoning" => {
                let thinking = reasoning_text(item);
                let encrypted = item.get("encrypted_content").and_then(Value::as_str);
                if !thinking.is_empty() {
                    content.push(anthropic::ResponseContent::Thinking {
                        content_type: "thinking".to_string(),
                        signature: signature_for_mode(&thinking, signature_mode),
                        thinking,
                    });
                    if encrypted.is_some() {
                        losses.push(AdapterLoss::ThinkingSignature);
                    }
                } else if let Some(encrypted) = encrypted {
                    // No summary to show, but the opaque blob is preserved verbatim so
                    // a later replay can send it back.
                    content.push(anthropic::ResponseContent::Other(json!({
                        "type": "redacted_thinking",
                        "data": encrypted,
                    })));
                }
            }
            "web_search_call" => web_search_items.push(item.clone()),
            other => {
                losses.push(AdapterLoss::UnsupportedBlock { block_type: other.to_string() });
            }
        }
    }

    // Server-tool pairs come after the text they support, mirroring Anthropic's
    // ordering (server_tool_use then its result), one pair per search.
    for item in &web_search_items {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("srvtoolu_nexus");
        let query = item.pointer("/action/query").and_then(Value::as_str).unwrap_or_default();
        content.push(anthropic::ResponseContent::Other(json!({
            "type": "server_tool_use",
            "id": id,
            "name": "web_search",
            "input": {"query": query},
        })));
        let results: Vec<Value> = annotations
            .iter()
            .map(|a| {
                json!({
                    "type": "web_search_result",
                    "title": a.get("title").cloned().unwrap_or_default(),
                    "url": a.get("url").cloned().unwrap_or_default(),
                    "encrypted_content": "",
                })
            })
            .collect();
        content.push(anthropic::ResponseContent::Other(json!({
            "type": "web_search_tool_result",
            "tool_use_id": id,
            "content": results,
        })));
        losses.push(AdapterLoss::ServerToolEncryptedContent);
    }
    if !annotations.is_empty() && web_search_items.is_empty() {
        losses.push(AdapterLoss::Citations);
    }

    let status = body.get("status").and_then(Value::as_str);
    let incomplete_reason = body.pointer("/incomplete_details/reason").and_then(Value::as_str);
    let stop_reason = stop_reason(status, incomplete_reason, has_tool_calls, has_refusal);

    let usage = body.get("usage").map(usage_from_responses).unwrap_or_default();
    let mut anthropic_usage = anthropic::Usage::from(&usage);
    anthropic_usage.service_tier =
        body.get("service_tier").and_then(Value::as_str).map(str::to_string);
    if !web_search_items.is_empty() {
        anthropic_usage.server_tool_use = Some(anthropic::ServerToolUse {
            web_search_requests: Some(web_search_items.len() as u32),
            web_fetch_requests: None,
        });
    }

    Ok((
        anthropic::AnthropicResponse {
            id,
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            content,
            model: original_model.to_string(),
            stop_reason,
            stop_sequence: None,
            usage: anthropic_usage,
        },
        losses,
    ))
}

/// Concatenate the reasoning summary (and, when present, the raw reasoning text).
fn reasoning_text(item: &Value) -> String {
    let mut out = String::new();
    for key in ["summary", "content"] {
        if let Some(entries) = item.get(key).and_then(Value::as_array) {
            for entry in entries {
                if let Some(text) = entry.get("text").and_then(Value::as_str) {
                    if !out.is_empty() {
                        out.push('\n');
                    }
                    out.push_str(text);
                }
            }
        }
    }
    out
}

// ═══════════════════════════════════════════════════════════════════════════════
// Streaming: Responses SSE -> Anthropic SSE
// ═══════════════════════════════════════════════════════════════════════════════

/// Which Anthropic block is currently open.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OpenKind {
    Text,
    Thinking,
    ToolUse,
}

#[derive(Debug)]
struct OpenBlock {
    kind: OpenKind,
    index: i32,
    /// For text blocks: distinguishes an `output_text` part from a `refusal` part.
    part_kind: &'static str,
    /// For tool blocks: whether any argument fragment was emitted.
    args_emitted: bool,
}

/// Incremental Responses SSE -> Anthropic SSE translator.
///
/// Feed every upstream event to [`translate`](Self::translate); it returns the
/// Anthropic events to forward (as JSON values, ready to be wrapped in
/// `event: <type>\ndata: ...`). [`finish`](Self::finish) closes the message at EOF,
/// exactly like the Chat path's COR-04 finalizer.
pub struct ResponsesStreamTranslator {
    original_model: String,
    signature_mode: SignatureMode,
    message_id: String,
    started: bool,
    next_index: i32,
    open: Option<OpenBlock>,
    thinking: String,
    annotations: Vec<Value>,
    pending_web_search: Vec<Value>,
    stop_reason: Option<String>,
    usage: IrUsage,
    saw_tool_call: bool,
    saw_refusal: bool,
    finished: bool,
    losses: Vec<AdapterLoss>,
}

impl ResponsesStreamTranslator {
    pub fn new(original_model: &str, signature_mode: SignatureMode) -> Self {
        Self {
            original_model: original_model.to_string(),
            signature_mode,
            message_id: "msg_nexus".to_string(),
            started: false,
            next_index: 0,
            open: None,
            thinking: String::new(),
            annotations: Vec::new(),
            pending_web_search: Vec::new(),
            stop_reason: None,
            usage: IrUsage::default(),
            saw_tool_call: false,
            saw_refusal: false,
            finished: false,
            losses: Vec::new(),
        }
    }

    /// Losses observed so far (value-free).
    pub fn losses(&self) -> &[AdapterLoss] {
        &self.losses
    }

    fn ensure_started(&mut self, out: &mut Vec<Value>) {
        if self.started {
            return;
        }
        self.started = true;
        out.push(json!({
            "type": "message_start",
            "message": {
                "id": self.message_id,
                "type": "message",
                "role": "assistant",
                "model": self.original_model,
                "usage": {
                    "input_tokens": self.usage.input_tokens,
                    "output_tokens": 0,
                    "cache_creation_input_tokens": self.usage.cache_creation_input_tokens.unwrap_or(0),
                    "cache_read_input_tokens": self.usage.cache_read_input_tokens.unwrap_or(0),
                },
            },
        }));
    }

    fn close_open(&mut self, out: &mut Vec<Value>) {
        let Some(open) = self.open.take() else {
            return;
        };
        if open.kind == OpenKind::Thinking {
            if let Some(signature) = signature_for_mode(&self.thinking, self.signature_mode) {
                out.push(json!({
                    "type": "content_block_delta",
                    "index": open.index,
                    "delta": {"type": "signature_delta", "signature": signature},
                }));
            }
            self.thinking.clear();
        }
        out.push(json!({"type": "content_block_stop", "index": open.index}));
    }

    fn open_block(&mut self, kind: OpenKind, out: &mut Vec<Value>, part_kind: &'static str) {
        if let Some(open) = &self.open {
            let same_part =
                open.kind == kind && (kind != OpenKind::Text || open.part_kind == part_kind);
            if same_part {
                return;
            }
        }
        self.close_open(out);
        let index = self.next_index;
        self.next_index += 1;
        let content_block = match kind {
            OpenKind::Text => json!({"type": "text", "text": ""}),
            OpenKind::Thinking => json!({"type": "thinking", "thinking": "", "signature": ""}),
            OpenKind::ToolUse => json!({"type": "tool_use", "id": "", "name": ""}),
        };
        out.push(json!({
            "type": "content_block_start",
            "index": index,
            "content_block": content_block,
        }));
        self.open = Some(OpenBlock { kind, index, part_kind, args_emitted: false });
        if kind == OpenKind::Thinking {
            self.thinking.clear();
        }
    }

    /// Translate one upstream event.
    pub fn translate(&mut self, event: &str, data: &Value) -> Vec<Value> {
        let mut out = Vec::new();
        if self.finished {
            return out;
        }
        match event {
            "response.created" => {
                if let Some(id) = data.pointer("/response/id").and_then(Value::as_str) {
                    self.message_id = id.to_string();
                }
                if let Some(usage) = data.pointer("/response/usage") {
                    self.usage = usage_from_responses(usage);
                }
                self.ensure_started(&mut out);
            }
            "response.in_progress" | "response.queued" => {}
            "response.output_item.added" => self.on_output_item_added(data, &mut out),
            "response.output_item.done" => self.on_output_item_done(data, &mut out),
            "response.content_part.added" => {
                let part_type =
                    data.pointer("/part/type").and_then(Value::as_str).unwrap_or("output_text");
                match part_type {
                    "output_text" => self.open_block(OpenKind::Text, &mut out, "text"),
                    "refusal" => {
                        self.saw_refusal = true;
                        self.open_block(OpenKind::Text, &mut out, "refusal");
                    }
                    _ => self.losses.push(AdapterLoss::UnsupportedBlock {
                        block_type: format!("content_part:{part_type}"),
                    }),
                }
            }
            "response.output_text.delta" => {
                self.ensure_started(&mut out);
                self.open_block(OpenKind::Text, &mut out, "text");
                if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                    self.emit_text(delta, &mut out);
                }
            }
            "response.refusal.delta" => {
                self.ensure_started(&mut out);
                self.saw_refusal = true;
                self.open_block(OpenKind::Text, &mut out, "refusal");
                if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                    self.emit_text(delta, &mut out);
                }
            }
            "response.function_call_arguments.delta" => {
                self.ensure_started(&mut out);
                if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                    self.emit_arguments(delta, &mut out);
                }
            }
            "response.function_call_arguments.done" => {
                if let Some(open) = &self.open {
                    if open.kind == OpenKind::ToolUse && !open.args_emitted {
                        let args = data.get("arguments").and_then(Value::as_str).unwrap_or("{}");
                        self.emit_arguments(args, &mut out);
                    }
                }
            }
            "response.reasoning_summary_text.delta" | "response.reasoning_text.delta" => {
                self.ensure_started(&mut out);
                self.open_block(OpenKind::Thinking, &mut out, "thinking");
                if let Some(delta) = data.get("delta").and_then(Value::as_str) {
                    self.thinking.push_str(delta);
                    out.push(json!({
                        "type": "content_block_delta",
                        "index": self.open.as_ref().map(|o| o.index).unwrap_or(0),
                        "delta": {"type": "thinking_delta", "thinking": delta},
                    }));
                }
            }
            "response.output_text.annotation.added" => {
                if let Some(annotation) = data.get("annotation") {
                    self.annotations.push(annotation.clone());
                }
            }
            "response.completed" => self.finish_message(data, "completed", &mut out),
            "response.incomplete" => self.finish_message(data, "incomplete", &mut out),
            "response.failed" => {
                let message = data
                    .pointer("/response/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("upstream response failed");
                self.fail(message, &mut out);
            }
            "error" => {
                let message =
                    data.get("message").and_then(Value::as_str).unwrap_or("upstream error");
                self.fail(message, &mut out);
            }
            other => {
                if classify_event(other) == EventDisposition::Unknown {
                    self.losses.push(AdapterLoss::UnconsumedEvent { event: other.to_string() });
                }
            }
        }
        out
    }

    fn on_output_item_added(&mut self, data: &Value, out: &mut Vec<Value>) {
        self.ensure_started(out);
        let item = &data["item"];
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("unknown");
        match item_type {
            // A new message item always starts a new Anthropic block.
            "message" => self.close_open(out),
            "function_call" => {
                self.saw_tool_call = true;
                self.close_open(out);
                let index = self.next_index;
                self.next_index += 1;
                let call_id = item.get("call_id").and_then(Value::as_str).unwrap_or_default();
                let name = item.get("name").and_then(Value::as_str).unwrap_or("tool");
                out.push(json!({
                    "type": "content_block_start",
                    "index": index,
                    "content_block": {
                        "type": "tool_use",
                        "id": crate::tool_id::sanitize_tool_id(call_id, index as usize),
                        "name": name,
                    },
                }));
                self.open = Some(OpenBlock {
                    kind: OpenKind::ToolUse,
                    index,
                    part_kind: "tool",
                    args_emitted: false,
                });
            }
            // The thinking block opens on the first reasoning delta, so a
            // reasoning item that only carries encrypted content emits nothing.
            "reasoning" => self.close_open(out),
            "web_search_call" => self.pending_web_search.push(item.clone()),
            other => {
                self.losses.push(AdapterLoss::UnsupportedBlock { block_type: other.to_string() })
            }
        }
    }

    fn on_output_item_done(&mut self, data: &Value, out: &mut Vec<Value>) {
        let item = &data["item"];
        let item_type = item.get("type").and_then(Value::as_str).unwrap_or("unknown");
        match item_type {
            "message" => self.close_open(out),
            "function_call" => {
                if let Some(open) = &self.open {
                    if open.kind == OpenKind::ToolUse && !open.args_emitted {
                        // Keep the block valid: a no-argument call is an empty object.
                        self.emit_arguments("{}", out);
                    }
                }
                self.close_open(out);
            }
            "reasoning" => self.close_open(out),
            // Server-tool pairs are emitted at the end of the message: the citation
            // annotations that populate the result usually arrive after the call item.
            "web_search_call" => self.pending_web_search.push(item.clone()),
            _ => {}
        }
    }

    /// Emit a server_tool_use + web_search_tool_result pair for every completed
    /// search, once the message's citation annotations are known.
    fn flush_web_searches(&mut self, out: &mut Vec<Value>) {
        let items = std::mem::take(&mut self.pending_web_search);
        for item in &items {
            self.emit_web_search_item(item, out);
        }
    }

    /// Emit a server_tool_use + web_search_tool_result pair for a completed search.
    fn emit_web_search_item(&mut self, item: &Value, out: &mut Vec<Value>) {
        let id = item.get("id").and_then(Value::as_str).unwrap_or("srvtoolu_nexus").to_string();
        let query =
            item.pointer("/action/query").and_then(Value::as_str).unwrap_or_default().to_string();

        let index = self.next_index;
        self.next_index += 2;
        out.push(json!({
            "type": "content_block_start",
            "index": index,
            "content_block": {"type": "server_tool_use", "id": id, "name": "web_search"},
        }));
        out.push(json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {
                "type": "input_json_delta",
                "partial_json": json!({"query": query}).to_string(),
            },
        }));
        out.push(json!({"type": "content_block_stop", "index": index}));

        let results: Vec<Value> = self
            .annotations
            .iter()
            .map(|a| {
                json!({
                    "type": "web_search_result",
                    "title": a.get("title").cloned().unwrap_or_default(),
                    "url": a.get("url").cloned().unwrap_or_default(),
                    "encrypted_content": "",
                })
            })
            .collect();
        out.push(json!({
            "type": "content_block_start",
            "index": index + 1,
            "content_block": {
                "type": "web_search_tool_result",
                "tool_use_id": id,
                "content": results,
            },
        }));
        out.push(json!({"type": "content_block_stop", "index": index + 1}));
        self.losses.push(AdapterLoss::ServerToolEncryptedContent);
    }

    fn emit_text(&mut self, text: &str, out: &mut Vec<Value>) {
        out.push(json!({
            "type": "content_block_delta",
            "index": self.open.as_ref().map(|o| o.index).unwrap_or(0),
            "delta": {"type": "text_delta", "text": text},
        }));
    }

    fn emit_arguments(&mut self, fragment: &str, out: &mut Vec<Value>) {
        let Some(open) = self.open.as_mut() else {
            return;
        };
        if open.kind != OpenKind::ToolUse {
            return;
        }
        open.args_emitted = true;
        let index = open.index;
        out.push(json!({
            "type": "content_block_delta",
            "index": index,
            "delta": {"type": "input_json_delta", "partial_json": fragment},
        }));
    }

    fn finish_message(&mut self, data: &Value, status: &str, out: &mut Vec<Value>) {
        self.ensure_started(out);
        if let Some(response) = data.get("response") {
            if let Some(usage) = response.get("usage") {
                self.usage = usage_from_responses(usage);
            }
            let incomplete_reason =
                response.pointer("/incomplete_details/reason").and_then(Value::as_str);
            self.stop_reason =
                stop_reason(Some(status), incomplete_reason, self.saw_tool_call, self.saw_refusal);
        }
        self.close_open(out);
        self.flush_web_searches(out);
        out.push(json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": self.stop_reason.clone().unwrap_or_else(|| "end_turn".to_string()),
                "stop_sequence": Value::Null,
            },
            "usage": self.usage_json(),
        }));
        out.push(json!({"type": "message_stop"}));
        self.finished = true;
    }

    fn fail(&mut self, message: &str, out: &mut Vec<Value>) {
        out.push(json!({
            "type": "error",
            "error": {"type": "api_error", "message": message},
        }));
        if self.started {
            self.close_open(out);
            out.push(json!({"type": "message_stop"}));
        }
        self.finished = true;
    }

    fn usage_json(&self) -> Value {
        let mut usage = json!({
            "input_tokens": self.usage.input_tokens,
            "output_tokens": self.usage.output_tokens,
            "cache_creation_input_tokens": self.usage.cache_creation_input_tokens.unwrap_or(0),
            "cache_read_input_tokens": self.usage.cache_read_input_tokens.unwrap_or(0),
        });
        if let Some(tier) = &self.usage.service_tier {
            usage["service_tier"] = json!(tier);
        }
        usage
    }

    /// EOF finalizer (COR-04 parity): close the message exactly once when the
    /// upstream ended without a terminal event.
    pub fn finish(&mut self) -> Vec<Value> {
        let mut out = Vec::new();
        if self.finished || !self.started {
            return out;
        }
        self.close_open(&mut out);
        self.flush_web_searches(&mut out);
        out.push(json!({
            "type": "message_delta",
            "delta": {
                "stop_reason": self.stop_reason.clone().unwrap_or_else(|| "end_turn".to_string()),
                "stop_sequence": Value::Null,
            },
            "usage": self.usage_json(),
        }));
        out.push(json!({"type": "message_stop"}));
        self.finished = true;
        out
    }
}

#[cfg(test)]
#[path = "responses_test.rs"]
mod responses_test;
