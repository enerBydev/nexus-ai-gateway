use std::sync::Arc;

use axum::http::HeaderValue;
use axum::response::IntoResponse;
use axum::Json;
use reqwest::Client;

use crate::config::Config;
use crate::error::{ProxyError, ProxyResult};
use crate::models::{anthropic, openai};
use crate::proxy::concurrency::{acquire_model_permit, insert_ratelimit_headers, ModelSemaphores};
use crate::proxy::retry::resilient_send;
use crate::transform;
use crate::web_fetch;

/// Search for web_fetch tool_use in an Anthropic response
pub(crate) fn find_web_fetch_in_response(
    resp: &anthropic::AnthropicResponse,
    enabled: bool,
) -> Option<(String, String, serde_json::Value)> {
    for content in &resp.content {
        if let anthropic::ResponseContent::ToolUse { id, name, input, .. } = content {
            if web_fetch::should_intercept(enabled, name) {
                return Some((id.clone(), name.clone(), input.clone()));
            }
        }
    }
    None
}

#[allow(clippy::too_many_arguments)]
pub(crate) async fn handle_non_streaming(
    config: Arc<Config>,
    client: Client,
    openai_req: openai::OpenAIRequest,
    original_req: anthropic::AnthropicRequest,
    upstream_name: &str,
    model_semaphores: ModelSemaphores,
    circuit_breaker: &crate::proxy::concurrency::CircuitBreaker,
    context_limit: u32,     // FIX 6: for token_scaling
    cc_context_window: u32, // Issue #28: resolved dynamically
    client_headers: crate::proxy::headers::ClientHeaders,
    // COR-24: effective capability values (context/output/price provenance) for headers.
    capability_report: crate::capabilities::CapabilityReport,
) -> ProxyResult<axum::response::Response> {
    // ╔═══════════════════════════════════════════╗
    // ║ Concurrency Shield: acquire model permit ║
    // ╚═══════════════════════════════════════════╝
    let acquire_result = acquire_model_permit(
        &model_semaphores,
        &openai_req.model,
        config.max_concurrent_per_model,
        config.permit_timeout_secs,
        config.max_queue_depth,
    )
    .await?;
    let _permit = acquire_result.permit;
    // Issue #59: captured once at acquisition time — attached to every response below,
    // including successful ones, so CC can self-throttle before hitting the limit.
    let available_permits = acquire_result.available_permits;
    let queue_depth = acquire_result.queue_depth;

    tracing::debug!(
        "Sending non-streaming request to {} (upstream: {})",
        config.get_upstream_url(upstream_name),
        upstream_name
    );
    tracing::debug!("Request model: {}", openai_req.model);

    // State for web_fetch interception loop
    let mut current_openai_req = openai_req;
    let mut current_messages = original_req.messages.clone();
    let mut fetch_count: u32 = 0;
    // Issue #76: total handler duration (including any WebFetch interception round-trips)
    // for nexus_upstream_duration_seconds.
    let request_start = std::time::Instant::now();

    loop {
        // === Resilient send with auto-retry on 429/400 ===
        let openai_resp = resilient_send(
            &client,
            &config,
            &mut current_openai_req,
            upstream_name,
            circuit_breaker,
            &client_headers,
        )
        .await?;

        if config.verbose {
            tracing::trace!(
                "Received OpenAI response: {}",
                serde_json::to_string_pretty(&openai_resp).unwrap_or_default()
            );
        }

        let anthropic_resp = transform::openai_to_anthropic(
            openai_resp,
            &original_req.model,
            Some(crate::proxy::token_scaling::TokenScalingParams {
                context_limit,
                cc_context_window,
            }),
        )?;

        // FIX 2: Check if context is nearly full after successful retry

        let scaled_input_tokens = anthropic_resp.usage.input_tokens;
        let context_threshold_pct = crate::proxy::get_overflow_threshold_pct();
        let context_threshold = cc_context_window * context_threshold_pct / 100;
        if scaled_input_tokens > context_threshold {
            tracing::warn!(
                "[WARN] Context nearly full ({} scaled tokens = {}% of {}K, threshold={}%) — returning ContextOverflow",
                scaled_input_tokens,
                scaled_input_tokens * 100 / cc_context_window,
                cc_context_window / 1000,
                context_threshold_pct
            );
            return Err(ProxyError::ContextOverflow(format!(
                "Context window {}% full ({}/{}, threshold={}%). Use /compact to reduce context.",
                scaled_input_tokens * 100 / cc_context_window,
                scaled_input_tokens / 1000,
                cc_context_window / 1000,
                context_threshold_pct
            )));
        }

        if config.verbose {
            tracing::trace!(
                "Transformed Anthropic response: {}",
                serde_json::to_string_pretty(&anthropic_resp).unwrap_or_default()
            );
        }

        // === WebFetch Interception ===
        if let Some((tool_id, tool_name, input)) =
            find_web_fetch_in_response(&anthropic_resp, config.web_fetch_enabled)
        {
            fetch_count += 1;
            if fetch_count > config.web_fetch_max_retries {
                tracing::warn!(
                    "[WebFetch] Max retries ({}) reached, returning as-is",
                    config.web_fetch_max_retries
                );
                // WebFetch max retries reached — return as-is (tokens already scaled via transform)
                let mut response = Json(anthropic_resp).into_response();
                insert_ratelimit_headers(response.headers_mut(), available_permits, queue_depth);
                // Issue #75: Expose actual upstream model
                if let Ok(val) = HeaderValue::from_str(&current_openai_req.model) {
                    response.headers_mut().insert("x-nexus-upstream-model", val);
                }
                if let Some(effort) = &current_openai_req.reasoning_effort {
                    if let Ok(val) = HeaderValue::from_str(effort) {
                        response.headers_mut().insert("x-nexus-effort-effective", val);
                    }
                }
                // COR-24: effective context/output values and whether they are verified.
                capability_report.insert_headers(response.headers_mut());
                return Ok(response);
            }

            let fetch_url = web_fetch::extract_url(&input)
                .ok_or_else(|| ProxyError::WebFetch("No URL in web_fetch input".into()))?;

            let content = web_fetch::execute_fetch(&fetch_url, &config)
                .await
                .unwrap_or_else(|e| format!("Error fetching {}: {}", fetch_url, e));

            tracing::info!(
                "[WebFetch] Fetch #{} complete: {} chars from {}",
                fetch_count,
                content.len(),
                fetch_url
            );

            // Build assistant message with the tool_use
            let assistant_tool_use = anthropic::Message {
                role: "assistant".to_string(),
                content: anthropic::MessageContent::Blocks(vec![
                    anthropic::ContentBlock::ToolUse {
                        id: tool_id.clone(),
                        name: tool_name,
                        input,
                    },
                ]),
                extra: serde_json::json!({}),
            };

            // Build user message with tool_result
            let user_tool_result = anthropic::Message {
                role: "user".to_string(),
                content: anthropic::MessageContent::Blocks(vec![
                    anthropic::ContentBlock::ToolResult {
                        tool_use_id: tool_id,
                        content: anthropic::ToolResultContent::Text(content),
                        is_error: None,
                    },
                ]),
                extra: serde_json::json!({}),
            };

            // Append to messages and rebuild request
            current_messages.push(assistant_tool_use);
            current_messages.push(user_tool_result);

            let mut rebuilt_req = original_req.clone();
            rebuilt_req.messages = current_messages.clone();
            let transform_result =
                transform::anthropic_to_openai(rebuilt_req, &config, upstream_name)?;
            current_openai_req = transform_result.request;

            tracing::info!(
                "[WebFetch] Re-sending to NIM with tool_result (attempt #{})",
                fetch_count
            );
            continue;
        }

        // No web_fetch found, return the response directly (tokens already scaled via transform)
        // Issue #76: capture usage before `anthropic_resp` moves into Json() below.
        let final_input_tokens = anthropic_resp.usage.input_tokens;
        let final_output_tokens = anthropic_resp.usage.output_tokens;
        let mut response = Json(anthropic_resp).into_response();
        insert_ratelimit_headers(response.headers_mut(), available_permits, queue_depth);
        // Issue #75: Expose actual upstream model
        if let Ok(val) = HeaderValue::from_str(&current_openai_req.model) {
            response.headers_mut().insert("x-nexus-upstream-model", val);
        }
        if let Some(effort) = &current_openai_req.reasoning_effort {
            if let Ok(val) = HeaderValue::from_str(effort) {
                response.headers_mut().insert("x-nexus-effort-effective", val);
            }
        }
        // COR-24: effective context/output values and whether they are verified.
        capability_report.insert_headers(response.headers_mut());
        // Issue #76: per-upstream-model metrics
        crate::telemetry::metrics::record_upstream_request(
            &current_openai_req.model,
            upstream_name,
            false,
        );
        crate::telemetry::metrics::record_upstream_duration(
            &current_openai_req.model,
            upstream_name,
            request_start.elapsed().as_secs_f64(),
        );
        crate::telemetry::metrics::record_upstream_tokens(
            &current_openai_req.model,
            final_input_tokens,
            final_output_tokens,
        );
        return Ok(response);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn response_with_tool(name: &str) -> anthropic::AnthropicResponse {
        anthropic::AnthropicResponse {
            id: "msg_test".to_string(),
            response_type: "message".to_string(),
            role: "assistant".to_string(),
            content: vec![anthropic::ResponseContent::ToolUse {
                content_type: "tool_use".to_string(),
                id: "toolu_test".to_string(),
                name: name.to_string(),
                input: serde_json::json!({"url": "https://example.com"}),
            }],
            model: "claude-sonnet-4-6".to_string(),
            stop_reason: Some("tool_use".to_string()),
            stop_sequence: None,
            usage: anthropic::Usage::default(),
        }
    }

    #[test]
    fn client_web_fetch_is_returned_to_harness() {
        assert!(find_web_fetch_in_response(&response_with_tool("WebFetch"), true).is_none());
    }

    #[test]
    fn anthropic_web_fetch_server_tool_is_detected() {
        let found = find_web_fetch_in_response(&response_with_tool("web_fetch_20250910"), true);
        assert!(found.is_some());
        assert!(
            find_web_fetch_in_response(&response_with_tool("web_fetch_20250910"), false).is_none(),
            "disabled interception must preserve the tool_use"
        );
    }
}
