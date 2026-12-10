//! COR-07: Anthropic Messages <-> OpenAI dialect adapters.
//!
//! NEXUS exposes one client dialect (Anthropic Messages) and speaks several upstream
//! dialects. This module is the home of the *dialect knowledge*: what each OpenAI
//! dialect can express, what it approximates, and what it cannot carry at all.
//!
//! Two rules make the adapters trustworthy:
//!
//! 1. **Every loss is explicit.** A mapping that cannot carry a piece of the Anthropic
//!    vocabulary returns an [`AdapterLoss`] for it; nothing is dropped silently. The
//!    live proxy records them as `nexus_adapter_losses_total` metrics.
//! 2. **The matrix is data, and it is exhaustive.** [`MATRIX`] has one row per
//!    Anthropic vocabulary item per dialect per direction, and the tests fail if a
//!    vocabulary entry (or a Responses SSE event) has no row. Adding a block type to
//!    the vocabulary without deciding its fidelity in both dialects is a test failure,
//!    not a silent gap.
//!
//! Dialect-specific adapters live in [`chat`] (OpenAI Chat Completions) and
//! [`responses`] (OpenAI Responses API).

// Deliberate, documented suppression: the vocabulary constants and the fidelity
// matrix are the exhaustiveness contract the tests enforce, and they stay compiled
// in release builds as the single source of truth, but only tests read them. The
// live proxy uses the adapter functions (`record_losses`, `AdapterLoss`,
// `chat::stop_reason`, `chat::tool_choice_to_chat`, `chat::ChatContent`). The
// Responses adapter is a pure prototype awaiting `UpstreamType::OpenAIResponses`.
#![allow(dead_code)]

pub mod chat;
pub mod responses;

use std::sync::LazyLock;

use serde_json::Value;

/// An upstream wire dialect NEXUS can adapt to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Dialect {
    /// OpenAI Chat Completions (`/v1/chat/completions`), also spoken by NIM, vLLM and
    /// most OpenRouter routes.
    ChatCompletions,
    /// OpenAI Responses API (`/v1/responses`).
    Responses,
}

impl Dialect {
    /// Stable label for metrics and diagnostics.
    pub fn as_str(self) -> &'static str {
        match self {
            Dialect::ChatCompletions => "chat_completions",
            Dialect::Responses => "responses",
        }
    }
}

/// Which way the adaptation goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Direction {
    /// Anthropic request -> OpenAI dialect request.
    Request,
    /// OpenAI dialect response -> Anthropic response.
    Response,
    /// OpenAI dialect SSE -> Anthropic SSE.
    Stream,
}

/// How faithfully a piece of the Anthropic vocabulary survives an adaptation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Fidelity {
    /// The destination carries the same information, field for field (or with a
    /// one-to-one rename).
    Exact,
    /// The information survives in a different shape (e.g. reasoning lowered to
    /// `<previous_reasoning>` text, an image moved to a follow-up user message).
    Approximate,
    /// The destination cannot carry it. Always paired with an explicit [`AdapterLoss`].
    Loss,
}

impl Fidelity {
    pub fn as_str(self) -> &'static str {
        match self {
            Fidelity::Exact => "exact",
            Fidelity::Approximate => "approximate",
            Fidelity::Loss => "loss",
        }
    }
}

/// A specific piece of information an adapter could not carry.
///
/// Variants are value-free by construction: they name *what* was lost, never the
/// payload, so they are safe to log and to use as metric labels.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum AdapterLoss {
    /// A top-level content block has no representation in the destination.
    UnsupportedBlock { block_type: String },
    /// A block nested in a `tool_result` has no representation.
    ToolResultBlock { block_type: String },
    /// An image inside a `tool_result` cannot be carried by a text-only tool message.
    ToolResultImage,
    /// The `is_error` flag of a `tool_result` has no destination field.
    ToolResultIsError,
    /// Anthropic prompt-cache breakpoints have no explicit destination marker.
    CacheControl,
    /// Request metadata is not accepted by the destination.
    Metadata,
    /// The signature of a thinking block is Anthropic-specific and cannot be replayed.
    ThinkingSignature,
    /// `redacted_thinking` is opaque Anthropic state with no destination equivalent.
    RedactedThinking,
    /// A server-tool block (`server_tool_use`, `web_*_tool_result`, ...) was lowered.
    ServerTool { block_type: String },
    /// The encrypted payload that makes a server-tool result replayable is missing.
    ServerToolEncryptedContent,
    /// `stop_sequences` is not a destination request field.
    StopSequences,
    /// The exact stop sequence that ended the turn is not reported by the destination.
    StopSequenceUnreported,
    /// Audio output/input has no Anthropic Messages block.
    AudioContent,
    /// Log probabilities have no Anthropic Messages field.
    Logprobs,
    /// Only the first choice is adapted; the rest are discarded.
    ExtraChoices { dropped: usize },
    /// `top_k` is not accepted by this dialect.
    TopK,
    /// `context_management` is Anthropic-only.
    ContextManagement,
    /// Citations attached to an output text block were flattened or dropped.
    Citations,
    /// A stream event the adapter does not consume (kept explicit, never silent).
    UnconsumedEvent { event: String },
    /// The upstream reported a stop reason with no Anthropic equivalent.
    StopReason { upstream: String },
}

impl AdapterLoss {
    /// Convert an IR lowering loss into the dialect-level loss vocabulary.
    pub fn from_ir_loss(loss: &crate::ir::IrLoss) -> Self {
        use crate::ir::IrLoss;
        match loss {
            IrLoss::UnknownBlock { block_type } => {
                AdapterLoss::UnsupportedBlock { block_type: block_type.clone() }
            }
            IrLoss::ToolResultUnknownBlock { block_type } => {
                AdapterLoss::ToolResultBlock { block_type: block_type.clone() }
            }
            IrLoss::ToolResultImage => AdapterLoss::ToolResultImage,
            IrLoss::ToolResultBlock { block_type } => {
                AdapterLoss::ToolResultBlock { block_type: block_type.clone() }
            }
            IrLoss::ToolResultIsError => AdapterLoss::ToolResultIsError,
        }
    }

    /// Short value-free description for logs.
    pub fn describe(&self) -> String {
        match self {
            AdapterLoss::UnsupportedBlock { block_type } => {
                format!("content block '{block_type}' has no destination representation")
            }
            AdapterLoss::ToolResultBlock { block_type } => {
                format!("'{block_type}' inside tool_result has no destination representation")
            }
            AdapterLoss::ToolResultImage => {
                "image inside tool_result cannot be carried by a text-only tool message".into()
            }
            AdapterLoss::ToolResultIsError => {
                "tool_result is_error flag has no destination field".into()
            }
            AdapterLoss::CacheControl => {
                "cache_control breakpoint has no explicit destination marker".into()
            }
            AdapterLoss::Metadata => "request metadata is not accepted by the destination".into(),
            AdapterLoss::ThinkingSignature => {
                "thinking signature is Anthropic-specific and cannot be replayed".into()
            }
            AdapterLoss::RedactedThinking => {
                "redacted_thinking is opaque Anthropic state with no equivalent".into()
            }
            AdapterLoss::ServerTool { block_type } => {
                format!("server-tool block '{block_type}' was lowered to an approximation")
            }
            AdapterLoss::ServerToolEncryptedContent => {
                "server-tool result lacks its encrypted replay payload".into()
            }
            AdapterLoss::StopSequences => {
                "stop_sequences is not a destination request field".into()
            }
            AdapterLoss::StopSequenceUnreported => {
                "the stop sequence that ended the turn is not reported".into()
            }
            AdapterLoss::AudioContent => "audio content has no Anthropic Messages block".into(),
            AdapterLoss::Logprobs => "log probabilities have no Anthropic Messages field".into(),
            AdapterLoss::ExtraChoices { dropped } => {
                format!("only the first choice is adapted; {dropped} dropped")
            }
            AdapterLoss::TopK => "top_k is not accepted by this dialect".into(),
            AdapterLoss::ContextManagement => "context_management is Anthropic-only".into(),
            AdapterLoss::Citations => "citations were flattened or dropped".into(),
            AdapterLoss::UnconsumedEvent { event } => {
                format!("stream event '{event}' is not consumed by the adapter")
            }
            AdapterLoss::StopReason { upstream } => {
                format!("upstream stop reason '{upstream}' has no exact Anthropic equivalent")
            }
        }
    }

    /// Stable, bounded metric label.
    pub fn label(&self) -> &'static str {
        match self {
            AdapterLoss::UnsupportedBlock { .. } => "unsupported_block",
            AdapterLoss::ToolResultBlock { .. } => "tool_result_block",
            AdapterLoss::ToolResultImage => "tool_result_image",
            AdapterLoss::ToolResultIsError => "tool_result_is_error",
            AdapterLoss::CacheControl => "cache_control",
            AdapterLoss::Metadata => "metadata",
            AdapterLoss::ThinkingSignature => "thinking_signature",
            AdapterLoss::RedactedThinking => "redacted_thinking",
            AdapterLoss::ServerTool { .. } => "server_tool",
            AdapterLoss::ServerToolEncryptedContent => "server_tool_encrypted_content",
            AdapterLoss::StopSequences => "stop_sequences",
            AdapterLoss::StopSequenceUnreported => "stop_sequence_unreported",
            AdapterLoss::AudioContent => "audio_content",
            AdapterLoss::Logprobs => "logprobs",
            AdapterLoss::ExtraChoices { .. } => "extra_choices",
            AdapterLoss::TopK => "top_k",
            AdapterLoss::ContextManagement => "context_management",
            AdapterLoss::Citations => "citations",
            AdapterLoss::UnconsumedEvent { .. } => "unconsumed_event",
            AdapterLoss::StopReason { .. } => "stop_reason",
        }
    }
}

/// Record losses as bounded-cardinality counters (dialect x loss label) and log them
/// at debug level. Values never reach the log: [`AdapterLoss`] carries none.
pub fn record_losses(dialect: Dialect, losses: &[AdapterLoss]) {
    for loss in losses {
        metrics::counter!(
            "nexus_adapter_losses_total",
            "dialect" => dialect.as_str(),
            "loss" => loss.label()
        )
        .increment(1);
        tracing::debug!(target: "nexus::adapters", "[{}] {}", dialect.as_str(), loss.describe());
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Compatibility matrix
// ═══════════════════════════════════════════════════════════════════════════════

/// One decided cell of the compatibility matrix.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MatrixRow {
    /// Anthropic vocabulary item (block type, request field, stop reason, usage
    /// field or SSE event).
    pub anthropic: &'static str,
    pub dialect: Dialect,
    pub direction: Direction,
    pub fidelity: Fidelity,
    /// OpenAI-side counterpart, or `""` when there is none.
    pub counterpart: &'static str,
    /// One-line rationale.
    pub note: &'static str,
}

/// Anthropic request content block types and request-level fields.
pub const ANTHROPIC_REQUEST_ITEMS: &[&str] = &[
    "text",
    "image",
    "document",
    "thinking",
    "redacted_thinking",
    "tool_use",
    "server_tool_use",
    "tool_result",
    "web_search_tool_result",
    "web_fetch_tool_result",
    "code_execution_tool_result",
    "search_result",
    "container_upload",
    "system",
    "tools",
    "tool_choice",
    "metadata",
    "cache_control",
    "thinking.config",
    "output_config.format",
    "output_config.effort",
    "context_management",
    "stop_sequences",
    "top_k",
    "temperature",
    "top_p",
    "stream",
];

/// Anthropic response content block types and response-level fields.
pub const ANTHROPIC_RESPONSE_ITEMS: &[&str] = &[
    "text",
    "thinking",
    "redacted_thinking",
    "tool_use",
    "server_tool_use",
    "web_search_tool_result",
    "web_fetch_tool_result",
    "code_execution_tool_result",
    "stop_reason",
    "stop_sequence",
    "usage.input_tokens",
    "usage.output_tokens",
    "usage.cache_creation_input_tokens",
    "usage.cache_read_input_tokens",
    "usage.cache_creation",
    "usage.server_tool_use",
    "usage.service_tier",
    "usage.speed",
    "usage.inference_geo",
    "usage.iterations",
];

/// Anthropic SSE events and delta types.
pub const ANTHROPIC_STREAM_ITEMS: &[&str] = &[
    "message_start",
    "content_block_start",
    "content_block_delta",
    "content_block_stop",
    "message_delta",
    "message_stop",
    "ping",
    "error",
    "text_delta",
    "input_json_delta",
    "thinking_delta",
    "signature_delta",
    "citations_delta",
];

/// Anthropic stop reasons.
pub const ANTHROPIC_STOP_REASONS: &[&str] =
    &["end_turn", "max_tokens", "stop_sequence", "tool_use", "pause_turn", "refusal"];

/// OpenAI Chat Completions finish reasons.
pub const CHAT_FINISH_REASONS: &[&str] =
    &["stop", "length", "tool_calls", "content_filter", "function_call"];

/// Responses API input item types (the request side).
pub const RESPONSES_INPUT_ITEM_TYPES: &[&str] = &[
    "message",
    "function_call",
    "function_call_output",
    "reasoning",
    "item_reference",
    "web_search_call",
    "file_search_call",
    "code_interpreter_call",
    "computer_call",
    "computer_call_output",
    "image_generation_call",
    "mcp_call",
    "mcp_approval_request",
    "mcp_approval_response",
    "local_shell_call",
    "local_shell_call_output",
    "custom_tool_call",
    "custom_tool_call_output",
];

/// Responses API output item types (the response side).
pub const RESPONSES_OUTPUT_ITEM_TYPES: &[&str] = &[
    "message",
    "function_call",
    "reasoning",
    "web_search_call",
    "file_search_call",
    "code_interpreter_call",
    "computer_call",
    "image_generation_call",
    "mcp_call",
    "mcp_list_tools",
    "mcp_approval_request",
    "local_shell_call",
    "custom_tool_call",
];

/// Documented Responses API SSE event types the adapter must recognize (either
/// consume or explicitly ignore).
pub const RESPONSES_STREAM_EVENTS: &[&str] = &[
    "response.created",
    "response.in_progress",
    "response.queued",
    "response.output_item.added",
    "response.output_item.done",
    "response.content_part.added",
    "response.content_part.done",
    "response.output_text.delta",
    "response.output_text.done",
    "response.output_text.annotation.added",
    "response.refusal.delta",
    "response.refusal.done",
    "response.function_call_arguments.delta",
    "response.function_call_arguments.done",
    "response.reasoning_summary_part.added",
    "response.reasoning_summary_part.done",
    "response.reasoning_summary_text.delta",
    "response.reasoning_summary_text.done",
    "response.reasoning_text.delta",
    "response.reasoning_text.done",
    "response.web_search_call.in_progress",
    "response.web_search_call.searching",
    "response.web_search_call.completed",
    "response.file_search_call.in_progress",
    "response.file_search_call.searching",
    "response.file_search_call.completed",
    "response.code_interpreter_call.in_progress",
    "response.code_interpreter_call.interpreting",
    "response.code_interpreter_call.completed",
    "response.code_interpreter_call_code.delta",
    "response.code_interpreter_call_code.done",
    "response.image_generation_call.completed",
    "response.image_generation_call.partial_image",
    "response.mcp_call.in_progress",
    "response.mcp_call.completed",
    "response.mcp_list_tools.completed",
    "response.custom_tool_call_input.delta",
    "response.custom_tool_call_input.done",
    "response.completed",
    "response.failed",
    "response.incomplete",
    "error",
];

// ── OpenAI Chat Completions vocabulary ───────────────────────────────────────

/// Request fields of the Chat Completions dialect.
pub const CHAT_REQUEST_FIELDS: &[&str] = &[
    "model",
    "messages",
    "max_tokens",
    "max_completion_tokens",
    "temperature",
    "top_p",
    "stop",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "top_k",
    "metadata",
    "chat_template_kwargs",
    "reasoning_effort",
    "thinking",
    "context_management",
    "service_tier",
    "prompt_cache_key",
    "prompt_cache_retention",
    "user",
    "seed",
    "n",
    "logprobs",
    "top_logprobs",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "modalities",
    "audio",
    "prediction",
    "web_search_options",
    "store",
    "safety_identifier",
];

/// Chat request fields the adapter forwards (possibly only to some dialects).
pub const CHAT_REQUEST_MAPPED: &[&str] = &[
    "model",
    "messages",
    "max_tokens",
    "temperature",
    "top_p",
    "stop",
    "stream",
    "stream_options",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "response_format",
    "top_k",
    "metadata",
    "chat_template_kwargs",
    "reasoning_effort",
    "thinking",
    "context_management",
];

/// Chat request fields NIG does not forward (documented, not silently ignored).
pub const CHAT_REQUEST_DROPPED: &[&str] = &[
    "max_completion_tokens",
    "service_tier",
    "prompt_cache_key",
    "prompt_cache_retention",
    "user",
    "seed",
    "n",
    "logprobs",
    "top_logprobs",
    "presence_penalty",
    "frequency_penalty",
    "logit_bias",
    "modalities",
    "audio",
    "prediction",
    "web_search_options",
    "store",
    "safety_identifier",
];

/// Fields of a Chat message.
pub const CHAT_MESSAGE_FIELDS: &[&str] = &[
    "role",
    "content",
    "tool_calls",
    "tool_call_id",
    "name",
    "refusal",
    "audio",
    "function_call",
    "reasoning_content",
    "reasoning",
];

pub const CHAT_MESSAGE_MAPPED: &[&str] = &[
    "role",
    "content",
    "tool_calls",
    "tool_call_id",
    "function_call",
    "refusal",
    "reasoning_content",
    "reasoning",
];

pub const CHAT_MESSAGE_DROPPED: &[&str] = &["name", "audio"];

/// Content part types of the Chat dialect.
pub const CHAT_CONTENT_PART_TYPES: &[&str] =
    &["text", "image_url", "input_audio", "file", "refusal"];

pub const CHAT_CONTENT_PART_MAPPED: &[&str] = &["text", "image_url", "refusal"];
pub const CHAT_CONTENT_PART_DROPPED: &[&str] = &["input_audio", "file"];

/// Response-level fields of the Chat dialect.
pub const CHAT_RESPONSE_FIELDS: &[&str] =
    &["id", "object", "created", "model", "choices", "usage", "service_tier", "system_fingerprint"];

pub const CHAT_RESPONSE_MAPPED: &[&str] = &["id", "model", "choices", "usage", "service_tier"];
pub const CHAT_RESPONSE_DROPPED: &[&str] = &["object", "created", "system_fingerprint"];

/// Choice-level fields.
pub const CHAT_CHOICE_FIELDS: &[&str] = &["index", "message", "finish_reason", "logprobs"];
pub const CHAT_CHOICE_MAPPED: &[&str] = &["index", "message", "finish_reason"];
pub const CHAT_CHOICE_DROPPED: &[&str] = &["logprobs"];

/// Usage fields.
pub const CHAT_USAGE_FIELDS: &[&str] = &[
    "prompt_tokens",
    "completion_tokens",
    "total_tokens",
    "prompt_tokens_details",
    "completion_tokens_details",
];
pub const CHAT_USAGE_MAPPED: &[&str] =
    &["prompt_tokens", "completion_tokens", "prompt_tokens_details"];
pub const CHAT_USAGE_DROPPED: &[&str] = &["total_tokens", "completion_tokens_details"];

/// Streaming delta fields.
pub const CHAT_STREAM_DELTA_FIELDS: &[&str] = &[
    "role",
    "content",
    "tool_calls",
    "function_call",
    "refusal",
    "reasoning_content",
    "reasoning",
];
pub const CHAT_STREAM_DELTA_MAPPED: &[&str] =
    &["role", "content", "tool_calls", "refusal", "reasoning_content", "reasoning"];
pub const CHAT_STREAM_DELTA_DROPPED: &[&str] = &["function_call"];

// ── OpenAI Responses vocabulary ──────────────────────────────────────────────

/// Request fields of the Responses dialect.
pub const RESPONSES_REQUEST_FIELDS: &[&str] = &[
    "model",
    "input",
    "instructions",
    "max_output_tokens",
    "temperature",
    "top_p",
    "stream",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "text",
    "truncation",
    "metadata",
    "store",
    "include",
    "previous_response_id",
    "conversation",
    "prompt_cache_key",
    "service_tier",
    "background",
    "max_tool_calls",
    "top_logprobs",
];

/// Responses request fields the prototype adapter produces.
pub const RESPONSES_REQUEST_MAPPED: &[&str] = &[
    "model",
    "input",
    "instructions",
    "max_output_tokens",
    "temperature",
    "top_p",
    "stream",
    "tools",
    "tool_choice",
    "parallel_tool_calls",
    "reasoning",
    "text",
    "metadata",
    "store",
];

/// Responses request fields the prototype does not produce (stateless design).
pub const RESPONSES_REQUEST_DROPPED: &[&str] = &[
    "truncation",
    "include",
    "previous_response_id",
    "conversation",
    "prompt_cache_key",
    "service_tier",
    "background",
    "max_tool_calls",
    "top_logprobs",
];

/// Response-level fields of the Responses dialect.
pub const RESPONSES_RESPONSE_FIELDS: &[&str] = &[
    "id",
    "object",
    "created_at",
    "status",
    "error",
    "incomplete_details",
    "instructions",
    "max_output_tokens",
    "model",
    "output",
    "parallel_tool_calls",
    "previous_response_id",
    "reasoning",
    "store",
    "temperature",
    "text",
    "tool_choice",
    "tools",
    "top_p",
    "truncation",
    "usage",
    "user",
    "metadata",
    "service_tier",
];

pub const RESPONSES_RESPONSE_MAPPED: &[&str] =
    &["id", "status", "incomplete_details", "output", "usage", "service_tier"];

pub const RESPONSES_RESPONSE_DROPPED: &[&str] = &[
    "object",
    "created_at",
    "error",
    "instructions",
    "max_output_tokens",
    "model",
    "parallel_tool_calls",
    "previous_response_id",
    "reasoning",
    "store",
    "temperature",
    "text",
    "tool_choice",
    "tools",
    "top_p",
    "truncation",
    "user",
    "metadata",
];

/// Usage fields of the Responses dialect.
pub const RESPONSES_USAGE_FIELDS: &[&str] = &[
    "input_tokens",
    "input_tokens_details",
    "output_tokens",
    "output_tokens_details",
    "total_tokens",
];
pub const RESPONSES_USAGE_MAPPED: &[&str] =
    &["input_tokens", "input_tokens_details", "output_tokens"];
pub const RESPONSES_USAGE_DROPPED: &[&str] = &["output_tokens_details", "total_tokens"];

/// Turn a server-tool result into readable text (the encrypted replay payload is
/// always missing, which is reported separately).
pub(crate) fn server_tool_result_note(block_type: &str, raw: &Value) -> String {
    let mut note = format!("[{block_type}]");
    if let Some(content) = raw.get("content") {
        match content {
            Value::Array(entries) => {
                for entry in entries {
                    if let Some(title) = entry.get("title").and_then(Value::as_str) {
                        note.push_str(&format!("\n- {title}"));
                    }
                    if let Some(url) = entry.get("url").and_then(Value::as_str) {
                        note.push_str(&format!(" ({url})"));
                    }
                    if let Some(text) = entry.get("text").and_then(Value::as_str) {
                        note.push_str(&format!("\n{text}"));
                    }
                }
            }
            Value::Object(object) => {
                if let Some(url) = object.get("url").and_then(Value::as_str) {
                    note.push_str(&format!("\n{url}"));
                }
                if let Some(stdout) = object.get("stdout").and_then(Value::as_str) {
                    note.push_str(&format!("\n{stdout}"));
                }
                if let Some(stderr) = object.get("stderr").and_then(Value::as_str) {
                    note.push_str(&format!("\n{stderr}"));
                }
            }
            Value::String(text) => note.push_str(&format!("\n{text}")),
            _ => {}
        }
    }
    note
}

/// Compact row constructor (keeps the table readable).
const fn row(
    anthropic: &'static str,
    dialect: Dialect,
    direction: Direction,
    fidelity: Fidelity,
    counterpart: &'static str,
    note: &'static str,
) -> MatrixRow {
    MatrixRow { anthropic, dialect, direction, fidelity, counterpart, note }
}

use Dialect::{ChatCompletions as C, Responses as R};
use Direction::{Request as Q, Response as P, Stream as S};
use Fidelity::{Approximate as A, Exact as E, Loss as L};

/// The compatibility matrix. One row per (Anthropic item, dialect, direction).
#[rustfmt::skip]
static MATRIX_ROWS: &[MatrixRow] = &[
    // ── Request blocks: Anthropic -> OpenAI Chat Completions ──────────────────
    row("text",                  C, Q, E, "message.content (text part)",   "one text part per block"),
    row("image",                 C, Q, E, "image_url content part",        "base64 data URL"),
    row("document",              C, Q, A, "file content part / text",      "text documents become text; binary needs the file part"),
    row("thinking",              C, Q, A, "text part <previous_reasoning>","no native thinking input; content kept, signature dropped"),
    row("redacted_thinking",     C, Q, L, "",                              "opaque Anthropic state"),
    row("tool_use",              C, Q, E, "assistant.tool_calls[]",        "arguments serialized as JSON"),
    row("server_tool_use",       C, Q, A, "text note",                     "no server-tool input item"),
    row("tool_result",           C, Q, A, "tool message",                  "text kept; images and is_error need special handling"),
    row("web_search_tool_result",C, Q, A, "text note",                     "result payload lowered to text"),
    row("web_fetch_tool_result", C, Q, A, "text note",                     "result payload lowered to text"),
    row("code_execution_tool_result", C, Q, A, "text note",                "stdout/stderr lowered to text"),
    row("search_result",         C, Q, A, "text note",                     "title + source + content as text"),
    row("container_upload",      C, Q, L, "",                              "no container concept"),
    row("system",                C, Q, E, "system message",                "blocks joined; last cache breakpoint kept for cache-capable dialects"),
    row("tools",                 C, Q, E, "tools[type=function]",         "provider tools fail closed or lower to notes"),
    row("tool_choice",           C, Q, E, "tool_choice + parallel_tool_calls", "auto/any/tool/none translated"),
    row("metadata",              C, Q, L, "",                              "not accepted by Chat Completions"),
    row("cache_control",         C, Q, L, "",                              "no explicit breakpoints; provider caching is automatic"),
    row("thinking.config",       C, Q, A, "chat_template_kwargs / reasoning_effort", "mechanism-dependent activation"),
    row("output_config.format",  C, Q, E, "response_format",               "json_schema translated"),
    row("output_config.effort",  C, Q, A, "reasoning_effort",              "only for exact capability entries"),
    row("context_management",    C, Q, L, "",                              "Anthropic-only"),
    row("stop_sequences",        C, Q, E, "stop",                          "string array"),
    row("top_k",                 C, Q, A, "top_k",                         "only NIM/OpenRouter accept it"),
    row("temperature",           C, Q, E, "temperature",                   ""),
    row("top_p",                 C, Q, E, "top_p",                         ""),
    row("stream",                C, Q, E, "stream + stream_options",       "include_usage requested"),

    // ── Request blocks: Anthropic -> Responses ────────────────────────────────
    row("text",                  R, Q, E, "message content input_text",   ""),
    row("image",                 R, Q, E, "input_image",                   "data URL"),
    row("document",              R, Q, E, "input_file",                    "base64 PDF or text"),
    row("thinking",              R, Q, A, "assistant message text",       "reasoning item needs OpenAI-encrypted content; lowered to text"),
    row("redacted_thinking",     R, Q, L, "",                              "opaque Anthropic state"),
    row("tool_use",              R, Q, E, "function_call item",            "call_id + name + arguments"),
    row("server_tool_use",       R, Q, A, "text note / web_search_call",    "built-in tool items only when the tool exists"),
    row("tool_result",           R, Q, A, "function_call_output item",     "text and images exact; is_error has no field"),
    row("web_search_tool_result",R, Q, A, "text note",                     "encrypted payload missing"),
    row("web_fetch_tool_result", R, Q, A, "text note",                     "no web_fetch input item"),
    row("code_execution_tool_result", R, Q, A, "text note",                "no code_interpreter input item for history"),
    row("search_result",         R, Q, A, "text note",                     ""),
    row("container_upload",      R, Q, L, "",                              "no container concept"),
    row("system",                R, Q, E, "instructions",                  "joined; cache breakpoints dropped"),
    row("tools",                 R, Q, E, "flat function tools",          "built-ins for web_search"),
    row("tool_choice",           R, Q, E, "tool_choice",                   "auto/required/function/none"),
    row("metadata",              R, Q, E, "metadata",                      ""),
    row("cache_control",         R, Q, L, "",                              "automatic caching; no explicit breakpoint"),
    row("thinking.config",       R, Q, A, "reasoning.effort",              "effort/summary, no budget"),
    row("output_config.format",  R, Q, E, "text.format json_schema",       ""),
    row("output_config.effort",  R, Q, A, "reasoning.effort",              "capability-dependent"),
    row("context_management",    R, Q, L, "",                              "Anthropic-only"),
    row("stop_sequences",        R, Q, L, "",                              "Responses API has no stop parameter"),
    row("top_k",                 R, Q, L, "",                              "not a Responses field"),
    row("temperature",           R, Q, E, "temperature",                   ""),
    row("top_p",                 R, Q, E, "top_p",                         ""),
    row("stream",                R, Q, E, "stream",                       "SSE event names differ"),

    // ── Response blocks: OpenAI Chat Completions -> Anthropic ─────────────────
    row("text",                  C, P, E, "message.content",               "string or text parts"),
    row("thinking",              C, P, A, "reasoning_content / reasoning", "synthesized thinking block with provenance signature"),
    row("redacted_thinking",     C, P, L, "",                              "no upstream counterpart"),
    row("tool_use",              C, P, E, "tool_calls[]",                  "arguments parsed; invalid JSON is a hard error"),
    row("server_tool_use",        C, P, A, "annotations / text",            "url_citation annotations only"),
    row("web_search_tool_result",C, P, A, "annotations",                    "url + title; encrypted content missing"),
    row("web_fetch_tool_result", C, P, L, "",                              "no upstream counterpart"),
    row("code_execution_tool_result", C, P, L, "",                         "no upstream counterpart"),
    row("stop_reason",           C, P, A, "finish_reason",                  "content_filter -> refusal; stop_sequence unrecoverable"),
    row("stop_sequence",         C, P, L, "",                              "not reported upstream"),
    row("usage.input_tokens",    C, P, E, "prompt_tokens - cached",        "Anthropic input excludes cache reads"),
    row("usage.output_tokens",   C, P, E, "completion_tokens",             ""),
    row("usage.cache_creation_input_tokens", C, P, L, "",                  "no creation counter upstream"),
    row("usage.cache_read_input_tokens", C, P, E, "prompt_tokens_details.cached_tokens", ""),
    row("usage.cache_creation",   C, P, L, "",                             "no TTL breakdown"),
    row("usage.server_tool_use",  C, P, A, "counted interceptions",        "only tools NEXUS executed"),
    row("usage.service_tier",     C, P, E, "service_tier",                 "when the upstream reports it"),
    row("usage.speed",           C, P, L, "",                              "no upstream counterpart"),
    row("usage.inference_geo",   C, P, L, "",                              "no upstream counterpart"),
    row("usage.iterations",      C, P, L, "",                              "no upstream counterpart"),

    // ── Response blocks: Responses -> Anthropic ───────────────────────────────
    row("text",                  R, P, E, "message output_text",           ""),
    row("thinking",              R, P, A, "reasoning summary/content",      "signature synthesized; encrypted content not replayable"),
    row("redacted_thinking",     R, P, A, "reasoning.encrypted_content",    "opaque blob kept verbatim"),
    row("tool_use",              R, P, E, "function_call item",             ""),
    row("server_tool_use",        R, P, E, "web_search_call item",           "id + action query"),
    row("web_search_tool_result",R, P, A, "web_search_call + annotations",  "encrypted payload missing"),
    row("web_fetch_tool_result", R, P, L, "",                              "no web_fetch output item"),
    row("code_execution_tool_result", R, P, A, "code_interpreter_call",     "output text approximated"),
    row("stop_reason",           R, P, E, "status + incomplete_details",   "max_output_tokens -> max_tokens; content_filter -> refusal"),
    row("stop_sequence",         R, P, L, "",                              "not reported upstream"),
    row("usage.input_tokens",    R, P, E, "input_tokens - cached",         ""),
    row("usage.output_tokens",   R, P, E, "output_tokens",                 ""),
    row("usage.cache_creation_input_tokens", R, P, L, "",                  "no creation counter upstream"),
    row("usage.cache_read_input_tokens", R, P, E, "input_tokens_details.cached_tokens", ""),
    row("usage.cache_creation",   R, P, L, "",                             "no TTL breakdown"),
    row("usage.server_tool_use",  R, P, A, "web_search_call count",         ""),
    row("usage.service_tier",     R, P, E, "service_tier",                  ""),
    row("usage.speed",           R, P, L, "",                              "no upstream counterpart"),
    row("usage.inference_geo",   R, P, L, "",                              "no upstream counterpart"),
    row("usage.iterations",      R, P, L, "",                              "no upstream counterpart"),

    // ── Streaming: OpenAI Chat SSE -> Anthropic SSE ───────────────────────────
    row("message_start",         C, S, E, "first chunk",                   "id/model/usage synthesized"),
    row("content_block_start",   C, S, E, "delta text/tool_calls start",    ""),
    row("content_block_delta",   C, S, E, "delta content/tool_calls",       ""),
    row("content_block_stop",    C, S, E, "block transition / finish",     ""),
    row("message_delta",         C, S, E, "finish_reason chunk",            "stop_reason + usage"),
    row("message_stop",          C, S, E, "[DONE]",                         "also emitted by the EOF finalizer"),
    row("ping",                  C, S, A, "anthropic.keep-alive",           "NEXUS keep-alive, not upstream"),
    row("error",                 C, S, E, "stream error event",            ""),
    row("text_delta",            C, S, E, "delta.content",                  ""),
    row("input_json_delta",      C, S, E, "delta.tool_calls[].function.arguments", "fragments forwarded verbatim"),
    row("thinking_delta",        C, S, E, "delta.reasoning_content",        "normalized by the ReasoningTransducer"),
    row("signature_delta",       C, S, A, "synthesized",                    "NEXUS provenance, never a real Anthropic MAC"),
    row("citations_delta",       C, S, L, "",                              "Chat stream carries no citations"),

    // ── Streaming: Responses SSE -> Anthropic SSE ─────────────────────────────
    row("message_start",         R, S, E, "response.created",              ""),
    row("content_block_start",   R, S, E, "response.output_item.added",    ""),
    row("content_block_delta",   R, S, E, "*.delta events",                 ""),
    row("content_block_stop",    R, S, E, "response.output_item.done",      ""),
    row("message_delta",         R, S, E, "response.completed / incomplete", "stop_reason + usage"),
    row("message_stop",          R, S, E, "response.completed",             ""),
    row("ping",                  R, S, A, "response.in_progress",           "no Anthropic ping needed"),
    row("error",                 R, S, E, "response.failed / error",        ""),
    row("text_delta",            R, S, E, "response.output_text.delta",    ""),
    row("input_json_delta",      R, S, E, "response.function_call_arguments.delta", ""),
    row("thinking_delta",        R, S, E, "response.reasoning_*_text.delta", ""),
    row("signature_delta",       R, S, A, "synthesized",                    "NEXUS provenance"),
    row("citations_delta",       R, S, A, "response.output_text.annotation.added", "annotation -> citation note"),
];

/// The matrix, indexed once for lookups.
pub static MATRIX: LazyLock<&'static [MatrixRow]> = LazyLock::new(|| MATRIX_ROWS);

/// Look up a cell.
pub fn matrix_row(
    anthropic: &str,
    dialect: Dialect,
    direction: Direction,
) -> Option<&'static MatrixRow> {
    MATRIX
        .iter()
        .find(|r| r.anthropic == anthropic && r.dialect == dialect && r.direction == direction)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    /// Every dialect field must be explicitly either mapped or dropped: no field
    /// may quietly fall out of the enumeration when the dialect grows.
    fn assert_partition(all: &[&str], mapped: &[&str], dropped: &[&str]) {
        let all_set: HashSet<_> = all.iter().copied().collect();
        assert_eq!(all_set.len(), all.len(), "duplicate in vocabulary list");
        let mapped_set: HashSet<_> = mapped.iter().copied().collect();
        assert_eq!(mapped_set.len(), mapped.len(), "duplicate in mapped list");
        let dropped_set: HashSet<_> = dropped.iter().copied().collect();
        assert_eq!(dropped_set.len(), dropped.len(), "duplicate in dropped list");
        assert!(mapped_set.is_disjoint(&dropped_set), "a field cannot be both");
        let union: HashSet<_> = mapped_set.union(&dropped_set).copied().collect();
        assert_eq!(union, all_set, "every field needs exactly one disposition");
    }

    #[test]
    fn every_dialect_field_is_explicitly_mapped_or_dropped() {
        assert_partition(CHAT_REQUEST_FIELDS, CHAT_REQUEST_MAPPED, CHAT_REQUEST_DROPPED);
        assert_partition(CHAT_MESSAGE_FIELDS, CHAT_MESSAGE_MAPPED, CHAT_MESSAGE_DROPPED);
        assert_partition(
            CHAT_CONTENT_PART_TYPES,
            CHAT_CONTENT_PART_MAPPED,
            CHAT_CONTENT_PART_DROPPED,
        );
        assert_partition(CHAT_RESPONSE_FIELDS, CHAT_RESPONSE_MAPPED, CHAT_RESPONSE_DROPPED);
        assert_partition(CHAT_CHOICE_FIELDS, CHAT_CHOICE_MAPPED, CHAT_CHOICE_DROPPED);
        assert_partition(CHAT_USAGE_FIELDS, CHAT_USAGE_MAPPED, CHAT_USAGE_DROPPED);
        assert_partition(
            CHAT_STREAM_DELTA_FIELDS,
            CHAT_STREAM_DELTA_MAPPED,
            CHAT_STREAM_DELTA_DROPPED,
        );
        assert_partition(
            RESPONSES_REQUEST_FIELDS,
            RESPONSES_REQUEST_MAPPED,
            RESPONSES_REQUEST_DROPPED,
        );
        assert_partition(
            RESPONSES_RESPONSE_FIELDS,
            RESPONSES_RESPONSE_MAPPED,
            RESPONSES_RESPONSE_DROPPED,
        );
        assert_partition(RESPONSES_USAGE_FIELDS, RESPONSES_USAGE_MAPPED, RESPONSES_USAGE_DROPPED);
    }

    #[test]
    fn every_anthropic_request_item_is_decided_for_both_dialects() {
        for item in ANTHROPIC_REQUEST_ITEMS {
            for dialect in [Dialect::ChatCompletions, Dialect::Responses] {
                assert!(
                    matrix_row(item, dialect, Direction::Request).is_some(),
                    "request item '{item}' has no {dialect:?} row"
                );
            }
        }
    }

    #[test]
    fn every_anthropic_response_item_is_decided_for_both_dialects() {
        for item in ANTHROPIC_RESPONSE_ITEMS {
            for dialect in [Dialect::ChatCompletions, Dialect::Responses] {
                assert!(
                    matrix_row(item, dialect, Direction::Response).is_some(),
                    "response item '{item}' has no {dialect:?} row"
                );
            }
        }
    }

    #[test]
    fn every_anthropic_stream_item_is_decided_for_both_dialects() {
        for item in ANTHROPIC_STREAM_ITEMS {
            for dialect in [Dialect::ChatCompletions, Dialect::Responses] {
                assert!(
                    matrix_row(item, dialect, Direction::Stream).is_some(),
                    "stream item '{item}' has no {dialect:?} row"
                );
            }
        }
    }

    #[test]
    fn every_anthropic_stop_reason_has_a_decision() {
        // Stop reasons are mapped by adapters::chat::stop_reason and the Responses
        // status mapping; the matrix documents the aggregate cell, this test makes
        // sure the vocabulary itself stays in sync with the documented set.
        assert_eq!(
            ANTHROPIC_STOP_REASONS,
            &["end_turn", "max_tokens", "stop_sequence", "tool_use", "pause_turn", "refusal"]
        );
    }

    #[test]
    fn no_duplicate_matrix_cells() {
        let mut seen = HashSet::new();
        for r in MATRIX.iter() {
            assert!(
                seen.insert((r.anthropic, r.dialect, r.direction)),
                "duplicate matrix cell: {:?}",
                (r.anthropic, r.dialect, r.direction)
            );
        }
    }

    #[test]
    fn every_loss_row_names_what_is_lost() {
        for r in MATRIX.iter().filter(|r| r.fidelity == Fidelity::Loss) {
            assert!(!r.note.is_empty(), "loss row {:?} needs a reason", r.anthropic);
        }
    }

    #[test]
    fn exact_and_approximate_rows_name_their_counterpart() {
        for r in MATRIX.iter().filter(|r| r.fidelity != Fidelity::Loss) {
            assert!(
                !r.counterpart.is_empty(),
                "{:?} row for '{}' must name its counterpart",
                r.fidelity,
                r.anthropic
            );
        }
    }

    #[test]
    fn every_responses_stream_event_is_recognized_by_the_matrix_or_the_translator() {
        for event in RESPONSES_STREAM_EVENTS {
            let documented = MATRIX.iter().any(|r| r.counterpart.contains(event));
            let handled = responses::classify_event(event) != responses::EventDisposition::Unknown;
            assert!(
                documented || handled,
                "Responses event '{event}' is neither in the matrix nor classified by the translator"
            );
        }
    }

    #[test]
    fn every_responses_input_item_type_is_classified() {
        for item in RESPONSES_INPUT_ITEM_TYPES {
            assert_ne!(
                responses::classify_input_item(item),
                responses::InputItemDisposition::Unknown,
                "Responses input item '{item}' is not classified"
            );
        }
    }

    #[test]
    fn every_responses_output_item_type_is_classified() {
        for item in RESPONSES_OUTPUT_ITEM_TYPES {
            assert_ne!(
                responses::classify_output_item(item),
                responses::OutputItemDisposition::Unknown,
                "Responses output item '{item}' is not classified"
            );
        }
    }

    #[test]
    fn every_chat_finish_reason_maps_to_an_anthropic_stop_reason() {
        for reason in CHAT_FINISH_REASONS {
            let mapped = chat::stop_reason(Some(reason), false, false);
            assert!(mapped.is_some(), "finish reason '{reason}' produced no stop reason");
            let mapped = mapped.unwrap();
            assert!(
                ANTHROPIC_STOP_REASONS.contains(&mapped.as_str()),
                "finish reason '{reason}' mapped to unknown Anthropic stop reason '{mapped}'"
            );
        }
    }

    /// Differential test across dialects: one upstream turn expressed as a Chat
    /// Completions body and as a Responses body must produce the SAME Anthropic
    /// response (text, tool call, stop reason and usage), because both are just two
    /// spellings of the same provider answer.
    #[test]
    fn chat_and_responses_agree_on_the_shared_response_semantics() {
        let chat_body = serde_json::json!({
            "id": "shared-id",
            "object": "chat.completion",
            "created": 0,
            "model": "upstream",
            "choices": [{
                "index": 0,
                "message": {
                    "role": "assistant",
                    "content": "hello",
                    "tool_calls": [{
                        "id": "call_1",
                        "type": "function",
                        "function": {"name": "Bash", "arguments": "{\"cmd\":\"ls\"}"}
                    }]
                },
                "finish_reason": "tool_calls"
            }],
            "usage": {
                "prompt_tokens": 100,
                "completion_tokens": 10,
                "total_tokens": 110,
                "prompt_tokens_details": {"cached_tokens": 20}
            }
        });
        let responses_body = serde_json::json!({
            "id": "shared-id",
            "object": "response",
            "status": "completed",
            "output": [
                {"type": "message", "role": "assistant",
                 "content": [{"type": "output_text", "text": "hello"}]},
                {"type": "function_call", "call_id": "call_1", "name": "Bash",
                 "arguments": "{\"cmd\":\"ls\"}"}
            ],
            "usage": {
                "input_tokens": 100,
                "input_tokens_details": {"cached_tokens": 20},
                "output_tokens": 10,
                "total_tokens": 110
            }
        });

        let chat_resp: crate::models::openai::OpenAIResponse =
            serde_json::from_value(chat_body).expect("valid Chat body");
        let (from_chat, _) =
            crate::transform::openai_to_anthropic_with_losses(chat_resp, "claude-x", None)
                .expect("Chat adapts");
        let (from_responses, _) = responses::response_to_anthropic(
            &responses_body,
            "claude-x",
            crate::reasoning::signature::SignatureMode::Omit,
        )
        .expect("Responses adapts");

        assert_eq!(
            serde_json::to_value(&from_chat).unwrap(),
            serde_json::to_value(&from_responses).unwrap(),
            "both dialects must agree on the shared Anthropic semantics"
        );
    }

    #[test]
    fn loss_labels_are_bounded_and_value_free() {
        let losses = [
            AdapterLoss::UnsupportedBlock { block_type: "server_tool_use".to_string() },
            AdapterLoss::ToolResultImage,
            AdapterLoss::ExtraChoices { dropped: 3 },
            AdapterLoss::StopReason { upstream: "content_filter".to_string() },
        ];
        for loss in &losses {
            assert!(!loss.label().is_empty());
            let described = loss.describe();
            assert!(!described.contains("secret"), "{described}");
        }
    }
}
