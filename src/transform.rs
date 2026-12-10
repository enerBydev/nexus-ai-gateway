use crate::config::{Config, UpstreamType};
use crate::error::{ProxyError, ProxyResult};
use crate::models::{anthropic, openai};
use serde_json::{json, Value};

/// Result of Anthropic -> OpenAI transformation
#[derive(Debug)]
pub struct TransformResult {
    /// The transformed OpenAI request
    pub request: openai::OpenAIRequest,
    /// Which upstream to route to
    pub upstream_name: String,
}

/// COR-14: which Anthropic-native request knobs a given upstream dialect accepts.
/// A knob is forwarded only when the target supports it; otherwise it is dropped
/// with a diagnostic instead of being silently lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct DialectCapabilities {
    /// `cache_control` markers on system/content/tool-result blocks (prompt caching).
    pub cache_control: bool,
    /// `top_k` sampling cutoff.
    pub top_k: bool,
    /// Request `metadata` (client identifiers).
    pub metadata: bool,
    /// `context_management` (context editing / tool-result clearing).
    pub context_management: bool,
}

/// COR-14: explicit per-dialect support matrix. Conservative by design: a field is
/// only forwarded where the upstream is documented to accept it.
pub(crate) fn dialect_capabilities(upstream: UpstreamType) -> DialectCapabilities {
    match upstream {
        // Anthropic Messages API: all four are native fields.
        UpstreamType::Anthropic => DialectCapabilities {
            cache_control: true,
            top_k: true,
            metadata: true,
            context_management: true,
        },
        // NIM / vLLM: accepts top_k sampling. No Anthropic cache markers, no
        // metadata passthrough, no context management.
        UpstreamType::NIM => DialectCapabilities {
            cache_control: false,
            top_k: true,
            metadata: false,
            context_management: false,
        },
        // OpenAI Chat Completions: no top_k, no cache markers, no metadata field on
        // this endpoint, no Anthropic context management.
        UpstreamType::OpenAI => DialectCapabilities {
            cache_control: false,
            top_k: false,
            metadata: false,
            context_management: false,
        },
        // OpenRouter: forwards top_k to the routed provider; the rest is not part of
        // its request schema.
        UpstreamType::OpenRouter => DialectCapabilities {
            cache_control: false,
            top_k: true,
            metadata: false,
            context_management: false,
        },
    }
}

/// COR-14: value-free diagnostic text for a knob the dialect cannot accept. It takes
/// only the field NAME, so metadata values cannot leak into logs by construction.
fn discard_diagnostic_message(field: &str, upstream: UpstreamType) -> String {
    format!("{field} discarded: {upstream} upstream does not accept it")
}

fn discard_diagnostic(field: &str, upstream: UpstreamType) {
    tracing::debug!(target: "nexus::dialect", "{}", discard_diagnostic_message(field, upstream));
}

/// COR-14: keep a cache_control marker only when the dialect supports Anthropic
/// prompt-cache breakpoints; otherwise drop it with a diagnostic (never the value).
fn resolve_cache_control(
    cache_control: Option<Value>,
    dialect: DialectCapabilities,
    upstream: UpstreamType,
) -> Option<Value> {
    match cache_control {
        Some(cc) if dialect.cache_control => Some(cc),
        Some(_) => {
            discard_diagnostic("cache_control", upstream);
            None
        }
        None => None,
    }
}

/// Resolve model name and upstream from model map or config defaults
/// Tier (opus/sonnet/haiku) of a Claude model id (Issue #105). Constrained to real
/// `claude-…-<tier>-…` ids (delimited, lowercased) so a non-Claude model that merely
/// contains a tier word is never rerouted by the family fallback.
fn model_tier(model: &str) -> Option<&'static str> {
    let m = model.to_ascii_lowercase();
    if !m.starts_with("claude-") {
        return None;
    }
    ["opus", "sonnet", "haiku"].into_iter().find(|t| m.contains(&format!("-{t}-")))
}

/// Length of the shared leading byte run between two ids.
fn common_prefix_len(a: &str, b: &str) -> usize {
    a.bytes().zip(b.bytes()).take_while(|(x, y)| x == y).count()
}

/// Issue #105: find the configured map entry that best covers an unmapped Claude id of the
/// same family. Newer CC builds ship ids (`claude-opus-4-8`, `claude-sonnet-4-5`, ...) the
/// map does not list yet; routing them to the closest same-tier mapping keeps opus/sonnet/
/// haiku usable across CC upgrades without a config change. Picks the same-tier key with the
/// longest shared prefix, breaking ties by the lexicographically largest key (a newer dotted
/// version sorts above an older dated snapshot, e.g. `claude-opus-4-6` > `claude-opus-4-20250115`).
fn best_family_match<'a>(
    req_model: &str,
    map: &'a std::collections::HashMap<String, crate::config::ModelRoute>,
) -> Option<(&'a String, &'a crate::config::ModelRoute)> {
    let tier = model_tier(req_model)?;
    map.iter()
        .filter(|(k, _)| model_tier(k) == Some(tier))
        .max_by_key(|(k, _)| (common_prefix_len(req_model, k), (*k).clone()))
}

pub(crate) fn resolve_model_and_upstream(
    req_model: &str,
    has_thinking: bool,
    config: &Config,
) -> (String, String) {
    // 1. Check Model Map first (highest priority)
    if let Some(route) = config.model_map.get(req_model) {
        tracing::info!(
            "[PIN] Model map hit: {} -> {}:{}",
            req_model,
            route.upstream_name,
            route.target_model
        );
        return (route.target_model.clone(), route.upstream_name.clone());
    }
    // 2. Issue #105: family fallback for newer CC model ids the map does not list yet
    // (e.g. claude-opus-4-8 -> the configured claude-opus-4-6 route). Without this an
    // unmapped id is forwarded verbatim and NVIDIA returns a raw "404 page not found".
    if let Some((matched, route)) = best_family_match(req_model, &config.model_map) {
        tracing::warn!(
            "[PIN] Model family fallback: {} -> {}:{} (no exact map; matched '{}' by family)",
            req_model,
            route.upstream_name,
            route.target_model,
            matched
        );
        return (route.target_model.clone(), route.upstream_name.clone());
    }
    // 3. Fallback to configured model overrides
    let model =
        if has_thinking { config.reasoning_model.clone() } else { config.completion_model.clone() }
            .unwrap_or_else(|| req_model.to_string());

    tracing::info!("[PIN] Model fallback: {} -> default:{}", req_model, model);
    (model, "default".to_string())
}

/// Transform Anthropic request to OpenAI format
/// Returns (OpenAIRequest, upstream_name) for routing
/// Translate CC's `output_config.format` (Anthropic structured-output, json_schema)
/// into an OpenAI `response_format` so NIM / OpenAI-compatible upstreams enforce the
/// schema. CC sends `{ "type": "json_schema", "schema": {...} }`; OpenAI expects
/// `{ "type": "json_schema", "json_schema": { "name", "schema", "strict" } }`.
/// Returns None when the request carries no json_schema format.
fn structured_output_to_response_format(extra: &serde_json::Value) -> Option<serde_json::Value> {
    let format = extra.get("output_config")?.get("format")?;
    if format.get("type")?.as_str()? != "json_schema" {
        return None;
    }
    let schema = format.get("schema")?;
    let name = format.get("name").and_then(|n| n.as_str()).unwrap_or("structured_output");
    Some(json!({
        "type": "json_schema",
        "json_schema": { "name": name, "schema": schema, "strict": true }
    }))
}

pub fn anthropic_to_openai(
    req: anthropic::AnthropicRequest,
    config: &Config,
    upstream_name: &str, // Issue #35 F9: for conditional chat_template_kwargs
) -> ProxyResult<TransformResult> {
    // Issue #58/#101/#57: resolve model FIRST (tiers 1-2) so the target model is known
    // before calling activate(). This breaks the prior circularity where activate() ran
    // before resolve_model_and_upstream(). Tier 3 (no map hit) uses has_thinking=true
    // (global_max default) because no per-model identity is known in that path.
    let upstream_type = config.get_upstream_type(upstream_name);

    // Tiers 1-2 resolve an explicit target and upstream. Tier 3 derives has_thinking from
    // the target's mechanism before choosing REASONING_MODEL vs COMPLETION_MODEL, so the
    // choice is made once and is the model actually sent upstream.
    let (model, route_mechanism, resolved_upstream) =
        if let Some(route) = config.model_map.get(&req.model) {
            tracing::info!(
                "[PIN] Model map hit: {} -> {}:{}",
                req.model,
                route.upstream_name,
                route.target_model
            );
            (route.target_model.clone(), route.thinking_mechanism, route.upstream_name.clone())
        } else if let Some((matched, route)) = best_family_match(&req.model, &config.model_map) {
            tracing::warn!(
                "[PIN] Model family fallback: {} -> {}:{} (no exact map; matched '{}' by family)",
                req.model,
                route.upstream_name,
                route.target_model,
                matched
            );
            (route.target_model.clone(), route.thinking_mechanism, route.upstream_name.clone())
        } else {
            let mechanism = config.resolve_thinking_mechanism(&req.model, upstream_type, None);
            let has_thinking = mechanism != crate::config::ThinkingMechanism::None;
            let model = if has_thinking {
                config.reasoning_model.clone()
            } else {
                config.completion_model.clone()
            }
            .unwrap_or_else(|| req.model.clone());
            tracing::info!(
                "[PIN] Model fallback: {} -> default:{} (mechanism={}, thinking={})",
                req.model,
                model,
                mechanism,
                has_thinking
            );
            (model, None, "default".to_string())
        };

    // Activate once for the model that will actually be sent upstream.
    let activation = crate::reasoning::activation::activate(
        upstream_type,
        &model,
        config,
        route_mechanism,
        req.extra.get("thinking"),
        req.max_tokens,
    );

    // COR-14: the dialect belongs to the upstream that will actually serve the request
    // (after model-map resolution), not to the pre-resolved name. Forward each
    // Anthropic-native knob only when that dialect accepts it; otherwise drop it with a
    // value-free diagnostic rather than losing it silently.
    let dialect_upstream = config.get_upstream_type(&resolved_upstream);
    let dialect = dialect_capabilities(dialect_upstream);

    let top_k = if dialect.top_k {
        req.top_k
    } else {
        if req.top_k.is_some() {
            discard_diagnostic("top_k", dialect_upstream);
        }
        None
    };
    let metadata = if dialect.metadata {
        req.metadata.clone()
    } else {
        if req.metadata.is_some() {
            discard_diagnostic("metadata", dialect_upstream);
        }
        None
    };
    let context_management = if dialect.context_management {
        req.extra.get("context_management").cloned()
    } else {
        if req.extra.get("context_management").is_some() {
            discard_diagnostic("context_management", dialect_upstream);
        }
        None
    };

    // Convert messages
    let mut openai_messages = Vec::new();

    // Add system message if present
    // NOTE: Some NIM models (e.g. Qwen3.5) only accept ONE system message.
    // CC sends system as array of blocks -> we consolidate into a single message.
    if let Some(system) = req.system {
        // Multiple system blocks collapse into one string message: keep the LAST
        // cache breakpoint (it covers the whole consolidated prefix).
        let mut system_cache_control = None;
        let system_text = match system {
            anthropic::SystemPrompt::Single(text) => text,
            anthropic::SystemPrompt::Multiple(messages) => messages
                .into_iter()
                .map(|m| {
                    if let Some(cc) =
                        resolve_cache_control(m.cache_control, dialect, dialect_upstream)
                    {
                        system_cache_control = Some(cc);
                    }
                    m.text
                })
                .collect::<Vec<_>>()
                .join("\n\n"),
        };
        openai_messages.push(openai::Message {
            role: "system".to_string(),
            content: Some(openai::MessageContent::Text(system_text)),
            tool_calls: None,
            tool_call_id: None,
            name: None,
            cache_control: system_cache_control,
        });
    }

    // Convert user/assistant messages
    for msg in req.messages {
        let converted = convert_message(msg, dialect, dialect_upstream)?;
        openai_messages.extend(converted);
    }

    // Convert tools
    let tools = if let Some(tools) = req.tools {
        let filtered: Vec<_> =
            tools.into_iter().filter(|t| t.tool_type.as_deref() != Some("BatchTool")).collect();

        if filtered.is_empty() {
            None
        } else {
            // Determine the tool format based on upstream type
            let tool_format = match dialect_upstream {
                UpstreamType::Anthropic => openai::ToolFormat::Anthropic,
                _ => openai::ToolFormat::OpenAI,
            };

            Some(
                filtered
                    .into_iter()
                    .map(|t| {
                        let is_provider_tool = matches!(
                            t.tool_type.as_deref(),
                            Some(kind) if kind != "BatchTool" && kind != "function"
                        );
                        if is_provider_tool && tool_format != openai::ToolFormat::Anthropic {
                            return Err(ProxyError::Transform(format!(
                                "Provider tool '{}' (type '{}') is not supported by OpenAI-compatible upstream '{}'",
                                t.name,
                                t.tool_type.as_deref().unwrap_or("unknown"),
                                upstream_name
                            )));
                        }

                        let parameters = if is_provider_tool {
                            None
                        } else {
                            Some(if t.input_schema.is_null() {
                                if crate::web_fetch::is_web_fetch_tool(&t.name) {
                                    // B3: web_fetch is a server tool with no input_schema. Give the
                                    // NIM model a real `url` parameter so it emits {"url":"..."}
                                    // instead of an empty {} (which makes URL extraction fail).
                                    // NEXUS intercepts the call and executes the fetch inline.
                                    tracing::debug!(
                                        "Tool '{}' is web_fetch — synthesizing url input schema",
                                        t.name
                                    );
                                    json!({
                                        "type": "object",
                                        "properties": {
                                            "url": { "type": "string", "description": "The URL to fetch" }
                                        },
                                        "required": ["url"]
                                    })
                                } else {
                                    tracing::debug!(
                                        "Tool '{}' has null input_schema, using default schema",
                                        t.name
                                    );
                                    json!({ "type": "object", "properties": {}, "required": [] })
                                }
                            } else {
                                ensure_valid_schema(clean_schema(t.input_schema))
                            })
                        };

                        Ok(openai::ToolSpec {
                            name: t.name,
                            description: t.description,
                            schema: parameters,
                            anthropic_type: if tool_format == openai::ToolFormat::Anthropic {
                                t.tool_type
                            } else {
                                None
                            },
                            tool_format: tool_format.clone(),
                        })
                    })
                    .collect::<ProxyResult<Vec<_>>>()?,
            )
        }
    } else {
        None
    };

    // Issue #57 (§8.2): when AnthropicApi thinking is active, force temperature and
    // top_p to None. The Anthropic Messages API requires temperature=1 (or omitted) when
    // thinking is enabled; sending a custom temperature causes a hard 400.
    let (temperature, top_p) =
        if activation.thinking.is_some() { (None, None) } else { (req.temperature, req.top_p) };

    // COR-07: translate the client's tool_choice into the destination's vocabulary.
    // The Anthropic dialect receives it verbatim (it is the native shape); OpenAI
    // dialects get the Chat Completions shape plus parallel_tool_calls.
    let (tool_choice, parallel_tool_calls) = match req.extra.get("tool_choice") {
        Some(raw) if dialect_upstream == UpstreamType::Anthropic => (Some(raw.clone()), None),
        Some(raw) => {
            let (choice, loss) = crate::adapters::chat::tool_choice_to_chat(raw);
            if let Some(loss) = loss {
                crate::adapters::record_losses(crate::adapters::Dialect::ChatCompletions, &[loss]);
            }
            (choice.tool_choice, choice.parallel_tool_calls)
        }
        None => (None, None),
    };

    Ok(TransformResult {
        request: openai::OpenAIRequest {
            model,
            messages: openai_messages,
            max_tokens: Some(req.max_tokens),
            temperature,
            top_p,
            stop: req.stop_sequences,
            stream: req.stream,
            // v6.1: Request token usage in streaming — NIM sends real counts in final chunk
            stream_options: if req.stream == Some(true) {
                Some(json!({"include_usage": true}))
            } else {
                None
            },
            tools,
            tool_choice,
            parallel_tool_calls,
            // Issue #35 Bug E / #90-B / #101: chat_template_kwargs resolved per-model.
            // Only ChatTemplate mechanism produces Some — Mistral/Devstral get None.
            chat_template_kwargs: activation.chat_template_kwargs.clone(),
            // MaxSupported: exact target capability, not the Claude effort verbatim.
            reasoning_effort: activation.reasoning_effort.clone(),
            // Issue #57: Anthropic-API thinking injection. Only AnthropicApi mechanism
            // produces Some — NIM/OpenAI/OpenRouter get None.
            thinking: activation.thinking.clone(),
            // #126: forward CC's structured-output schema (output_config.format) as an
            // OpenAI response_format so NIM upstreams enforce it instead of returning
            // free-form prose (which made CC's headless verdict fail with "Execution error").
            response_format: structured_output_to_response_format(&req.extra),
            // COR-14: gated above by dialect capability.
            top_k,
            metadata,
            context_management,
        },
        upstream_name: resolved_upstream,
    })
}

/// Convert a single Anthropic message to one or more OpenAI messages, through the
/// canonical IR (COR-25). Order is preserved (content before a tool_result stays
/// before it, and the tool message is emitted at its original position), unknown
/// blocks and unsupported tool_result content are reported instead of dropped.
/// COR-14: `dialect` decides whether Anthropic-only markers (`cache_control`) survive.
fn convert_message(
    msg: anthropic::Message,
    dialect: DialectCapabilities,
    upstream: UpstreamType,
) -> ProxyResult<Vec<openai::Message>> {
    let ir = crate::ir::IrMessage::from(&msg);
    let (messages, losses) = lower_message_to_openai(&ir, dialect, upstream)?;
    for loss in &losses {
        tracing::debug!(target: "nexus::ir", "{}", loss.describe());
        crate::adapters::record_losses(
            crate::adapters::Dialect::ChatCompletions,
            &[crate::adapters::AdapterLoss::from_ir_loss(loss)],
        );
    }
    Ok(messages)
}

/// Flush the accumulated OpenAI message (content parts + tool calls), if any.
fn flush_openai_message(
    out: &mut Vec<openai::Message>,
    role: &str,
    parts: &mut Vec<openai::ContentPart>,
    tool_calls: &mut Vec<openai::ToolCall>,
    cache_control: &mut Option<Value>,
) {
    if parts.is_empty() && tool_calls.is_empty() {
        return;
    }
    let taken = std::mem::take(parts);
    let content = match taken.len() {
        0 => None,
        1 => match taken.into_iter().next() {
            Some(openai::ContentPart::Text { text }) => Some(openai::MessageContent::Text(text)),
            Some(other) => Some(openai::MessageContent::Parts(vec![other])),
            None => None,
        },
        _ => Some(openai::MessageContent::Parts(taken)),
    };
    out.push(openai::Message {
        role: role.to_string(),
        content,
        tool_calls: if tool_calls.is_empty() { None } else { Some(std::mem::take(tool_calls)) },
        tool_call_id: None,
        name: None,
        cache_control: cache_control.take(),
    });
}

/// Lower one IR message to OpenAI messages, reporting every unrepresentable piece.
pub(crate) fn lower_message_to_openai(
    msg: &crate::ir::IrMessage,
    dialect: DialectCapabilities,
    upstream: UpstreamType,
) -> ProxyResult<(Vec<openai::Message>, Vec<crate::ir::IrLoss>)> {
    use crate::ir::{IrContent, IrLoss, IrMessageContent};

    let mut out = Vec::new();
    let mut losses = Vec::new();

    let blocks = match &msg.content {
        IrMessageContent::Text(text) => {
            out.push(openai::Message {
                role: msg.role.as_wire().to_string(),
                content: Some(openai::MessageContent::Text(text.clone())),
                tool_calls: None,
                tool_call_id: None,
                name: None,
                cache_control: None,
            });
            return Ok((out, losses));
        }
        IrMessageContent::Blocks(blocks) => blocks,
    };

    let mut parts: Vec<openai::ContentPart> = Vec::new();
    let mut tool_calls: Vec<openai::ToolCall> = Vec::new();
    let mut cache_control: Option<Value> = None;

    for block in blocks {
        match block {
            IrContent::Text { text, cache_control: block_cc } => {
                if let Some(cc) = resolve_cache_control(block_cc.clone(), dialect, upstream) {
                    cache_control = Some(cc);
                }
                parts.push(openai::ContentPart::Text { text: text.clone() });
            }
            IrContent::Image { source } => {
                parts.push(openai::ContentPart::ImageUrl {
                    image_url: openai::ImageUrl {
                        url: format!("data:{};base64,{}", source.media_type, source.data),
                    },
                });
            }
            IrContent::ToolUse { id, name, input } => {
                tool_calls.push(openai::ToolCall {
                    // Issue #90: idempotent defense-in-depth on the request path.
                    id: crate::tool_id::sanitize_tool_id(id, 0),
                    call_type: "function".to_string(),
                    function: openai::FunctionCall {
                        name: name.clone(),
                        arguments: serde_json::to_string(input)
                            .map_err(ProxyError::Serialization)?,
                    },
                });
            }
            IrContent::Thinking { thinking, signature } => {
                // Phase 8 / Issue #90-B (ARB L5 reconciliation): prior reasoning is
                // lowered to <previous_reasoning> text for OpenAI/NIM upstreams, which
                // have no native thinking block. The signature is DROPPED (never
                // rewritten) so the vercel/ai#9351 overwrite bug cannot occur.
                if !thinking.is_empty() {
                    let synthetic = signature
                        .as_deref()
                        .map(crate::reasoning::signature::is_nexus_provenance)
                        .unwrap_or(true);
                    if !synthetic {
                        tracing::trace!(
                            target: "nexus::reasoning",
                            "real Anthropic thinking lowered to context for OpenAI-compatible upstream"
                        );
                    }
                    parts.push(openai::ContentPart::Text {
                        text: format!("<previous_reasoning>\n{}\n</previous_reasoning>", thinking),
                    });
                }
            }
            IrContent::ToolResult { tool_use_id, content, is_error } => {
                // COR-25: flush first, so the tool message keeps its original position
                // relative to the text of the same message.
                flush_openai_message(
                    &mut out,
                    msg.role.as_wire(),
                    &mut parts,
                    &mut tool_calls,
                    &mut cache_control,
                );
                let mut tool_result_cache_control = None;
                let text_content = lower_tool_result_content(
                    content,
                    dialect,
                    upstream,
                    &mut tool_result_cache_control,
                    &mut losses,
                );
                if is_error.is_some() {
                    losses.push(IrLoss::ToolResultIsError);
                }
                out.push(openai::Message {
                    role: "tool".to_string(),
                    content: Some(openai::MessageContent::Text(text_content)),
                    tool_calls: None,
                    tool_call_id: Some(crate::tool_id::sanitize_tool_id(tool_use_id, 0)),
                    name: None,
                    cache_control: tool_result_cache_control,
                });
            }
            IrContent::Unknown(_) => {
                losses.push(IrLoss::UnknownBlock { block_type: block.kind().to_string() });
            }
        }
    }
    flush_openai_message(
        &mut out,
        msg.role.as_wire(),
        &mut parts,
        &mut tool_calls,
        &mut cache_control,
    );

    Ok((out, losses))
}

/// Flatten a tool_result's structured content to the text an OpenAI tool message can
/// carry, reporting every block it cannot represent (images, unknowns, non-text).
fn lower_tool_result_content(
    content: &crate::ir::IrToolResultContent,
    dialect: DialectCapabilities,
    upstream: UpstreamType,
    cache_control_out: &mut Option<Value>,
    losses: &mut Vec<crate::ir::IrLoss>,
) -> String {
    use crate::ir::{IrContent, IrLoss};
    match content {
        crate::ir::IrToolResultContent::Text(text) => text.clone(),
        crate::ir::IrToolResultContent::Blocks(blocks) => blocks
            .iter()
            .filter_map(|block| match block {
                IrContent::Text { text, cache_control } => {
                    if let Some(cc) =
                        resolve_cache_control(cache_control.clone(), dialect, upstream)
                    {
                        *cache_control_out = Some(cc);
                    }
                    Some(text.clone())
                }
                IrContent::Image { .. } => {
                    losses.push(IrLoss::ToolResultImage);
                    None
                }
                IrContent::Unknown(_) => {
                    losses.push(IrLoss::ToolResultUnknownBlock {
                        block_type: block.kind().to_string(),
                    });
                    None
                }
                other => {
                    losses.push(IrLoss::ToolResultBlock { block_type: other.kind().to_string() });
                    None
                }
            })
            .collect::<Vec<_>>()
            .join("\n"),
    }
}

/// Clean JSON schema by removing unsupported formats
fn clean_schema(mut schema: Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        // Remove "format": "uri"
        if obj.get("format").and_then(|v| v.as_str()) == Some("uri") {
            obj.remove("format");
        }

        // Recursively clean nested schemas
        if let Some(properties) = obj.get_mut("properties").and_then(|v| v.as_object_mut()) {
            for (_, value) in properties.iter_mut() {
                *value = clean_schema(value.clone());
            }
        }

        if let Some(items) = obj.get_mut("items") {
            *items = clean_schema(items.clone());
        }
    }

    schema
}

/// Ensure schema has minimum required fields for OpenAI/NIM compatibility
/// Prevents 422 errors when CC sends tools with empty/minimal input_schema (e.g. WebSearch)
fn ensure_valid_schema(mut schema: Value) -> Value {
    if let Some(obj) = schema.as_object_mut() {
        if !obj.contains_key("type") {
            obj.insert("type".to_string(), json!("object"));
        }
        if !obj.contains_key("properties") {
            obj.insert("properties".to_string(), json!({}));
        }
    } else {
        // schema is null, empty, or non-object -> replace entirely
        schema = json!({"type": "object", "properties": {}});
    }
    schema
}

/// Build the response content for synthesized NIM reasoning (Issue #90-B F5 · ARB L4):
/// in `durable` mode the reasoning is transported as visible `<thinking>` text (no
/// thinking block — 100% cross-backend safe, never rejected by Anthropic-direct);
/// otherwise it is a thinking block carrying the provenance signature for the mode.
pub(crate) fn reasoning_response_block(
    clean: String,
    mode: crate::reasoning::signature::SignatureMode,
) -> anthropic::ResponseContent {
    use crate::reasoning::signature::SignatureMode;
    if mode == SignatureMode::Durable {
        anthropic::ResponseContent::Text {
            content_type: "text".to_string(),
            text: format!("<thinking>\n{clean}\n</thinking>"),
        }
    } else {
        anthropic::ResponseContent::Thinking {
            signature: crate::reasoning::signature::signature_for_mode(&clean, mode),
            content_type: "thinking".to_string(),
            thinking: clean,
        }
    }
}

/// Transform OpenAI response to Anthropic format
/// Phase 6: Now receives original_model to preserve ClaudeModelID in response
#[allow(dead_code)] // Compatibility wrapper; production uses the loss-reporting variant.
pub fn openai_to_anthropic(
    resp: openai::OpenAIResponse,
    original_model: &str,
    scaling: Option<crate::proxy::token_scaling::TokenScalingParams>,
) -> ProxyResult<anthropic::AnthropicResponse> {
    openai_to_anthropic_with_losses(resp, original_model, scaling).map(|(response, _)| response)
}

/// COR-07: same as [`openai_to_anthropic`] but also returns every piece of the
/// upstream reply that could not be carried into the Anthropic response, so the
/// caller can record them as metrics instead of losing them silently.
pub fn openai_to_anthropic_with_losses(
    resp: openai::OpenAIResponse,
    original_model: &str,
    scaling: Option<crate::proxy::token_scaling::TokenScalingParams>,
) -> ProxyResult<(anthropic::AnthropicResponse, Vec<crate::adapters::AdapterLoss>)> {
    use crate::adapters::{chat::ChatContent, AdapterLoss};

    let mut losses = Vec::new();
    if resp.choices.len() > 1 {
        losses.push(AdapterLoss::ExtraChoices { dropped: resp.choices.len() - 1 });
    }
    let choice = resp
        .choices
        .first()
        .ok_or_else(|| ProxyError::Transform("No choices in response".to_string()))?;

    let mut content = Vec::new();

    // Phase 10: Check for reasoning/thinking content from NIM
    // Universal: check reasoning_content first, fall back to reasoning (Kimi K2.5)
    let reasoning_val =
        choice.message.reasoning_content.as_ref().or(choice.message.reasoning.as_ref());
    if let Some(reasoning) = reasoning_val {
        let clean = crate::reasoning::transducer::normalize_full(reasoning);
        if !clean.is_empty() {
            let mode = crate::reasoning::signature::SignatureMode::from_env();
            content.push(reasoning_response_block(clean, mode));
        }
    }

    // The assistant `content` is a string or an array of typed parts.
    let parsed = choice.message.content.as_ref().map(ChatContent::from_value).unwrap_or_default();

    // Add text content if present
    if !parsed.text.is_empty() {
        content.push(anthropic::ResponseContent::Text {
            content_type: "text".to_string(),
            text: parsed.text.clone(),
        });
    }
    if !parsed.annotations.is_empty() {
        // url_citation annotations have no Anthropic text-block field; the URLs are
        // still visible in the text when the upstream inlined them.
        losses.push(AdapterLoss::Citations);
    }
    if parsed.audio.is_some() {
        losses.push(AdapterLoss::AudioContent);
    }
    if parsed.unknown_parts > 0 {
        losses.push(AdapterLoss::UnsupportedBlock { block_type: "chat_content_part".to_string() });
    }

    // A refusal is a real turn outcome: carry its text and report `refusal` below.
    let refusal_text = parsed.refusal.clone().or_else(|| choice.message.refusal.clone());
    let has_refusal = refusal_text.as_ref().is_some_and(|r| !r.is_empty());
    if let Some(refusal) = refusal_text {
        if !refusal.is_empty() {
            content.push(anthropic::ResponseContent::Text {
                content_type: "text".to_string(),
                text: refusal,
            });
        }
    }

    // Add tool calls if present (modern tool_calls, then the legacy function_call).
    let mut raw_calls: Vec<(String, String, String)> = choice
        .message
        .tool_calls
        .as_ref()
        .map(|calls| {
            calls
                .iter()
                .map(|c| (c.id.clone(), c.function.name.clone(), c.function.arguments.clone()))
                .collect()
        })
        .unwrap_or_default();
    if raw_calls.is_empty() {
        if let Some(call) = &choice.message.function_call {
            raw_calls.push((
                format!("toolu_legacy_{}", content.len()),
                call.name.clone(),
                call.arguments.clone(),
            ));
        }
    }
    for (i, (id, name, raw_args)) in raw_calls.iter().enumerate() {
        // COR-19: never coerce invalid arguments to `{}` — that hands CC a tool_use
        // with empty input and can execute the wrong tool call. The one well-defined
        // exception is an EMPTY string, which OpenAI-style upstreams emit for tools
        // that take no parameters.
        let input: Value = if raw_args.trim().is_empty() {
            json!({})
        } else {
            serde_json::from_str(raw_args).map_err(|e| {
                ProxyError::Transform(format!(
                    "Tool call '{}' (id '{}') returned invalid JSON arguments: {} (raw: {})",
                    name,
                    id,
                    e,
                    crate::str_utils::safe_truncate(raw_args, 200)
                ))
            })?
        };

        content.push(anthropic::ResponseContent::ToolUse {
            content_type: "tool_use".to_string(),
            // Issue #90: sanitize ids like `functions.Bash:0` to Anthropic's ^[A-Za-z0-9_-]+$.
            id: crate::tool_id::sanitize_tool_id(id, i),
            name: name.clone(),
            input,
        });
    }

    // Phase 4: Detect tool_calls to set stop_reason correctly
    let has_tool_calls = !raw_calls.is_empty();

    // COR-19/COR-07: single source of truth for the mapping (also used by the
    // streaming path). `finish_reason=length` wins over tool calls: the turn was
    // truncated, so CC must see `max_tokens` (and continue/compact) instead of
    // treating the partial tool call as a complete `tool_use` turn. A refusal wins
    // over a tool call for the same reason: the turn was filtered.
    let stop_reason = crate::adapters::chat::stop_reason(
        choice.finish_reason.as_deref(),
        has_tool_calls,
        has_refusal,
    );

    let mut usage = {
        // Issue #119: usage is now Option (degenerate NIM 200s omit it). Default to 0.
        let raw_input = resp.usage.as_ref().map(|u| u.prompt_tokens).unwrap_or(0);
        let raw_output = resp.usage.as_ref().map(|u| u.completion_tokens).unwrap_or(0);
        // Issue #40: extract cached tokens from upstream when available.
        // OpenAI-compatible APIs report prompt_tokens_details.cached_tokens;
        // NIM/others omit it -> defaults to 0 (correct, no caching).
        let raw_cached = resp
            .usage
            .as_ref()
            .and_then(|u| u.prompt_tokens_details.as_ref())
            .map(|d| d.cached_tokens)
            .unwrap_or(0);
        // Clamp cached to total prompt tokens (defensive: upstream should never
        // report cached > prompt, but malformed responses must not inflate usage).
        let raw_cached = raw_cached.min(raw_input);
        // Non-cached portion: total prompt tokens minus cached tokens.
        // In Anthropic format, input_tokens = fresh (non-cached) tokens only.
        let raw_non_cached = raw_input - raw_cached;
        if let Some(params) = scaling {
            let scaled = crate::proxy::token_scaling::scale_token_usage(
                raw_non_cached,
                raw_output,
                params.context_limit,
                params.cc_context_window,
                "transform",
            );
            let scaled_cache = if raw_cached > 0 {
                crate::proxy::token_scaling::scale_token_usage(
                    raw_cached,
                    0,
                    params.context_limit,
                    params.cc_context_window,
                    "transform-cache",
                )
                .input
            } else {
                0
            };
            anthropic::Usage {
                input_tokens: scaled.input,
                output_tokens: scaled.output,
                cache_creation_input_tokens: Some(0),
                cache_read_input_tokens: Some(scaled_cache),
                ..Default::default()
            }
        } else {
            anthropic::Usage {
                input_tokens: raw_non_cached,
                output_tokens: raw_output,
                cache_creation_input_tokens: Some(0),
                cache_read_input_tokens: Some(raw_cached),
                ..Default::default()
            }
        }
    };
    // The service tier that served the request is carried verbatim.
    usage.service_tier = resp.service_tier.clone();

    Ok((
        anthropic::AnthropicResponse {
            id: resp.id,
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            content,
            model: original_model.to_string(), // Phase 6: preserve original ClaudeModelID
            stop_reason,
            stop_sequence: None,
            usage,
        },
        losses,
    ))
}

/// Map OpenAI finish reason to Anthropic stop reason
/// Phase 5: Added has_tool_calls parameter for tool detection
///
/// COR-19: priority is explicit. A truncated turn (`length`) is reported as
/// `max_tokens` even when the model managed to emit a tool call before running out of
/// budget: the arguments may be incomplete, so telling CC `tool_use` would make it
/// execute a half-written call. Otherwise any tool call means `tool_use`.
///
/// COR-07: the decision itself lives in [`crate::adapters::chat::stop_reason`], shared
/// with the streaming and batch response paths; this wrapper keeps the historical
/// signature for callers that do not track refusals.
#[allow(dead_code)] // Historical API kept for callers that do not track refusals.
pub fn map_stop_reason(finish_reason: Option<&str>, has_tool_calls: bool) -> Option<String> {
    crate::adapters::chat::stop_reason(finish_reason, has_tool_calls, false)
}

#[cfg(test)]
#[path = "transform_test.rs"]
mod transform_test;
