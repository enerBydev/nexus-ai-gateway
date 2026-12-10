use std::sync::Arc;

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

/// Issue #75 / COR-07: report which target served the request and how many
/// upstream models the fallback chain skipped, using the router's header contract
/// so the two proxies cannot drift.
fn insert_attempt_headers(
    headers: &mut axum::http::HeaderMap,
    openai_req: &openai::OpenAIRequest,
    upstream_name: &str,
    fallback_count: usize,
) {
    crate::provider::router::AttemptHeaders {
        target: crate::provider::TargetKey::new(upstream_name, openai_req.model.clone()),
        fallback_count: fallback_count as u32,
        effort_effective: openai_req.reasoning_effort.clone(),
    }
    .insert(headers);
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
    // COR-26: per-model calibration + the precheck estimate for the original request.
    calibration: crate::tokenizer::CalibrationFactors,
    precomputed_estimate: u32,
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
        let (openai_resp, fallback_count) = resilient_send(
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

        // COR-26: upstream usage is authoritative for accounting/calibration when it
        // exists. Only the first upstream reply matches the precheck estimate: a
        // web_fetch re-send appends a tool_result the estimate does not include.
        if fetch_count == 0 {
            crate::tokenizer::observe_upstream_usage(
                &calibration,
                &current_openai_req.model,
                precomputed_estimate,
                openai_resp.usage.as_ref(),
            );
        }

        let (anthropic_resp, adapter_losses) = transform::openai_to_anthropic_with_losses(
            openai_resp,
            &original_req.model,
            Some(crate::proxy::token_scaling::TokenScalingParams {
                context_limit,
                cc_context_window,
            }),
        )?;
        crate::adapters::record_losses(crate::adapters::Dialect::ChatCompletions, &adapter_losses);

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
                insert_attempt_headers(
                    response.headers_mut(),
                    &current_openai_req,
                    upstream_name,
                    fallback_count,
                );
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
        insert_attempt_headers(
            response.headers_mut(),
            &current_openai_req,
            upstream_name,
            fallback_count,
        );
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

    // ── COR-26: the non-streaming path learns from authoritative upstream usage ──

    fn handler_config(base_url: String) -> Config {
        let mut upstreams = std::collections::HashMap::new();
        upstreams.insert(
            "default".to_string(),
            crate::config::UpstreamConfig { base_url, api_key: None, upstream_type: None },
        );
        Config {
            port: 8315,
            bind_addr: "127.0.0.1".to_string(),
            admin_bind_addr: "127.0.0.1".to_string(),
            admin_port: 8316,
            admin_auth_token: None,
            client_auth_token: None,
            base_url: "http://127.0.0.1:9".to_string(),
            api_key: None,
            reasoning_model: None,
            completion_model: None,
            debug: false,
            verbose: false,
            web_fetch_enabled: false,
            web_fetch_max_retries: 0,
            web_fetch_timeout_secs: 0,
            upstreams,
            model_map: Default::default(),
            max_concurrent_per_model: 5,
            permit_timeout_secs: 180,
            max_queue_depth: 20,
            upstream_type: crate::config::UpstreamType::NIM,
            cb_enabled: false,
            cb_threshold: 10,
            cb_recovery_secs: 60,
            cc_model_context_windows: Default::default(),
            telemetry_enabled: false,
            telemetry_beacon_url: None,
            beacon_auth_token: None,
            telemetry_dir: "/tmp".to_string(),
            telemetry_db_path: "/tmp/nexus-telemetry.db".to_string(),
            telemetry_retention_days: 30,
            telemetry_secret_path: "/tmp/nexus-telemetry-secret".to_string(),
            config_path: None,
            env_file_path: None,
            telemetry_disabled_reason: None,
            disable_health_check: true,
            disable_thinking_models: Vec::new(),
            thinking_budget_tokens: None,
            max_request_body_bytes: 32 * 1024 * 1024,
            cors_allowed_origins: Vec::new(),
            edit_rescue_enabled: false,
        }
    }

    #[tokio::test]
    async fn upstream_usage_trains_calibration() {
        use wiremock::matchers::{method, path};
        use wiremock::{Mock, MockServer, ResponseTemplate};

        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(ResponseTemplate::new(200).set_body_json(serde_json::json!({
                "id": "chatcmpl-1",
                "object": "chat.completion",
                "created": 0,
                "model": "test-model",
                "choices": [{
                    "index": 0,
                    "message": {"role": "assistant", "content": "hello"},
                    "finish_reason": "stop"
                }],
                "usage": {"prompt_tokens": 500, "completion_tokens": 20, "total_tokens": 520}
            })))
            .mount(&server)
            .await;

        let config = std::sync::Arc::new(handler_config(server.uri()));
        let openai_req: openai::OpenAIRequest = serde_json::from_value(serde_json::json!({
            "model": "test-model",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 64
        }))
        .expect("valid OpenAI request");
        let original_req: anthropic::AnthropicRequest = serde_json::from_value(serde_json::json!({
            "model": "claude-sonnet-4-6",
            "messages": [{"role": "user", "content": "hi"}],
            "max_tokens": 64
        }))
        .expect("valid Anthropic request");
        let semaphores =
            std::sync::Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));
        let breaker =
            std::sync::Arc::new(crate::proxy::concurrency::CircuitBreakerMap::new(false, 10, 60));
        let calibration = crate::tokenizer::CalibrationFactors::new();
        let headers =
            crate::proxy::headers::ClientHeaders::from_headers(&axum::http::HeaderMap::new());

        let response = handle_non_streaming(
            config,
            reqwest::Client::new(),
            openai_req,
            original_req,
            "default",
            semaphores,
            &breaker,
            180_000,
            180_000,
            headers,
            crate::capabilities::CapabilityReport::resolve(
                crate::config::UpstreamType::NIM,
                "default",
                "test-model",
                180_000,
                180_000,
                crate::capabilities::ContextSource::Fallback,
            ),
            calibration.clone(),
            100, // tiktoken estimate for the precheck
        )
        .await
        .expect("upstream 200 must produce a response");

        assert_eq!(response.status(), axum::http::StatusCode::OK);
        assert_eq!(
            calibration.observation_count("test-model"),
            1,
            "authoritative upstream usage feeds the calibration"
        );
        assert!(
            calibration.get("test-model") > 1.0,
            "500 real vs 100 estimated must raise the factor"
        );
    }

    #[test]
    fn attempt_headers_report_target_fallback_and_effort() {
        let openai_req: openai::OpenAIRequest = serde_json::from_value(serde_json::json!({
            "model": "fallback-model",
            "messages": [{"role": "user", "content": "hi"}],
            "reasoning_effort": "high"
        }))
        .expect("valid OpenAI request");

        let mut headers = axum::http::HeaderMap::new();
        insert_attempt_headers(&mut headers, &openai_req, "bigmodel", 2);

        assert_eq!(headers["x-nexus-target"], "bigmodel");
        assert_eq!(headers["x-nexus-upstream-model"], "fallback-model");
        assert_eq!(headers["x-nexus-fallback-count"], "2");
        assert_eq!(headers["x-nexus-effort-effective"], "high");
    }
}
