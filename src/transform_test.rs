#[cfg(test)]
mod tests {
    use crate::config::{Config, ModelRoute};
    use crate::models::anthropic::{AnthropicRequest, ContentBlock, Message, MessageContent, Tool};
    use crate::reasoning::transducer::normalize_full;
    use crate::transform::anthropic_to_openai;
    use serde_json::json;
    use std::collections::HashMap;

    /// Helper to create a minimal Config for testing
    fn test_config() -> Config {
        Config {
            port: 8315,
            bind_addr: "127.0.0.1".to_string(),
            admin_bind_addr: "127.0.0.1".to_string(),
            admin_port: 8316,
            admin_auth_token: None,
            client_auth_token: None,
            base_url: "http://localhost:11434".to_string(),
            api_key: None,
            reasoning_model: None,
            completion_model: None,
            debug: false,
            verbose: false,
            web_fetch_enabled: true,
            web_fetch_max_retries: 3,
            web_fetch_timeout_secs: 15,
            upstreams: HashMap::new(),
            model_map: HashMap::new(),
            max_concurrent_per_model: 5,
            permit_timeout_secs: 180,
            max_queue_depth: 20,
            upstream_type: crate::config::UpstreamType::NIM,
            cb_enabled: false,
            cb_threshold: 10,
            cb_recovery_secs: 60,
            cc_model_context_windows: HashMap::new(),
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
            disable_health_check: false,
            disable_thinking_models: Vec::new(),
            thinking_budget_tokens: None,
            max_request_body_bytes: 32 * 1024 * 1024,
            cors_allowed_origins: Vec::new(),
            edit_rescue_enabled: false,
        }
    }

    /// Helper to create a Config with model map for testing
    fn test_config_with_model_map() -> Config {
        let mut config = test_config();
        config.model_map.insert(
            "claude-opus-4-6".to_string(),
            ModelRoute {
                upstream_name: "bigmodel".to_string(),
                target_model: "z-ai/glm5".to_string(),
                thinking_mechanism: None,
            },
        );
        // Insert bigmodel upstream entry so get_upstream_type can resolve it
        config.upstreams.insert(
            "bigmodel".to_string(),
            crate::config::UpstreamConfig {
                base_url: "http://bigmodel:11434".to_string(),
                api_key: None,
                upstream_type: None, // inherits global type by default
            },
        );
        config
    }

    fn request_with_tools(tools: Vec<Tool>) -> AnthropicRequest {
        AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: Some(tools),
            system: None,
            metadata: None,
            extra: json!({}),
        }
    }

    fn web_search_provider_tool() -> Tool {
        Tool {
            name: "web_search".to_string(),
            description: None,
            input_schema: json!(null),
            tool_type: Some("web_search_20250305".to_string()),
        }
    }

    #[test]
    fn anthropic_provider_tool_omits_input_schema() {
        let mut config = test_config();
        config.upstream_type = crate::config::UpstreamType::Anthropic;
        let result = anthropic_to_openai(
            request_with_tools(vec![web_search_provider_tool()]),
            &config,
            "default",
        )
        .expect("native Anthropic provider tool should pass through");
        let body = serde_json::to_value(result.request).expect("serialize request");
        let tool = &body["tools"][0];

        assert_eq!(tool["type"], "web_search_20250305");
        assert_eq!(tool["name"], "web_search");
        assert!(tool.get("input_schema").is_none());
        assert!(tool.get("function").is_none());
    }

    #[test]
    fn openai_provider_tool_fails_closed_before_upstream() {
        let error = anthropic_to_openai(
            request_with_tools(vec![web_search_provider_tool()]),
            &test_config(),
            "default",
        )
        .expect_err("OpenAI cannot represent an Anthropic provider tool");

        match error {
            crate::error::ProxyError::Transform(message) => {
                assert!(message.contains("web_search_20250305"));
                assert!(message.contains("not supported"));
            }
            other => panic!("expected Transform error, got {other:?}"),
        }
    }

    #[test]
    fn function_tool_with_null_schema_uses_fallback() {
        let result = anthropic_to_openai(
            request_with_tools(vec![Tool {
                name: "WebSearch".to_string(),
                description: None,
                input_schema: json!(null),
                tool_type: None,
            }]),
            &test_config(),
            "default",
        )
        .expect("function tools retain the compatibility fallback");
        let body = serde_json::to_value(result.request).expect("serialize request");
        let tool = &body["tools"][0];

        assert_eq!(tool["type"], "function");
        assert_eq!(tool["function"]["name"], "WebSearch");
        assert_eq!(tool["function"]["parameters"]["type"], "object");
    }

    #[test]
    fn nemotron_uses_max_supported_effort_not_claude_level() {
        for requested in ["medium", "high", "max"] {
            let mut config = test_config();
            config.model_map.insert(
                "claude-sonnet-4-6".to_string(),
                ModelRoute {
                    upstream_name: "default".to_string(),
                    target_model: "nvidia/nemotron-3-ultra-550b-a55b".to_string(),
                    thinking_mechanism: None,
                },
            );
            let req = AnthropicRequest {
                model: "claude-sonnet-4-6".to_string(),
                messages: vec![],
                max_tokens: 4096,
                temperature: None,
                top_p: None,
                top_k: None,
                stop_sequences: None,
                stream: None,
                tools: None,
                system: None,
                metadata: None,
                extra: json!({"output_config": {"effort": requested}}),
            };

            let result = anthropic_to_openai(req, &config, "default")
                .expect("Nemotron transform should succeed");
            let body = serde_json::to_value(result.request).expect("serialize request");
            assert_eq!(body["reasoning_effort"], "high", "requested={requested}");
            assert_eq!(body["chat_template_kwargs"]["enable_thinking"], true);
        }
    }

    #[test]
    fn unknown_effort_capability_does_not_forward_claude_level() {
        let req = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({"output_config": {"effort": "max"}}),
        };
        let result =
            anthropic_to_openai(req, &test_config(), "default").expect("transform should succeed");
        let body = serde_json::to_value(result.request).expect("serialize request");
        assert!(body.get("reasoning_effort").is_none());
    }

    fn minimal_request(model: &str) -> AnthropicRequest {
        AnthropicRequest {
            model: model.to_string(),
            messages: vec![Message {
                role: "user".to_string(),
                content: MessageContent::Text("hello".to_string()),
                extra: json!({}),
            }],
            max_tokens: 64,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        }
    }

    #[test]
    fn tier3_uses_completion_model_when_thinking_disabled() {
        let mut config = test_config();
        config.upstream_type = crate::config::UpstreamType::OpenAI;
        config.completion_model = Some("completion-x".to_string());
        config.reasoning_model = Some("reasoning-x".to_string());

        let result = anthropic_to_openai(minimal_request("claude-sonnet-4-6"), &config, "default")
            .expect("transform");
        assert_eq!(result.request.model, "completion-x");
    }

    #[test]
    fn tier3_uses_reasoning_model_when_thinking_enabled() {
        let mut config = test_config();
        config.completion_model = Some("completion-x".to_string());
        config.reasoning_model = Some("reasoning-x".to_string());

        let result = anthropic_to_openai(minimal_request("claude-sonnet-4-6"), &config, "default")
            .expect("transform");
        assert_eq!(result.request.model, "reasoning-x");
    }

    #[test]
    fn explicit_route_wins_over_default_models() {
        let mut config = test_config_with_model_map();
        config.completion_model = Some("completion-x".to_string());
        config.reasoning_model = Some("reasoning-x".to_string());

        let result = anthropic_to_openai(minimal_request("claude-opus-4-6"), &config, "bigmodel")
            .expect("transform");
        assert_eq!(result.request.model, "z-ai/glm5");
        assert_eq!(result.upstream_name, "bigmodel");
    }

    #[test]
    fn test_structured_output_translated_to_response_format() {
        // #126: CC headless mode sends output_config.format (json_schema). NEXUS must
        // translate it to an OpenAI response_format so NIM enforces the schema instead
        // of returning free-form prose (which made CC's verdict fail with "Execution error").
        let schema = json!({
            "type": "object",
            "properties": {
                "ok": {"type": "boolean"},
                "reason": {"type": "string"}
            },
            "required": ["ok", "reason"],
            "additionalProperties": false
        });
        let req = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({
                "output_config": { "format": {"type": "json_schema", "schema": schema} }
            }),
        };
        let config = test_config();
        let result =
            anthropic_to_openai(req, &config, "default").expect("Transform should succeed");

        let rf = result
            .request
            .response_format
            .expect("response_format must be set when output_config.format is json_schema");
        assert_eq!(rf["type"], "json_schema");
        assert_eq!(rf["json_schema"]["name"], "structured_output");
        assert_eq!(rf["json_schema"]["strict"], true);
        assert_eq!(rf["json_schema"]["schema"]["required"][0], "ok");
    }

    #[test]
    fn test_no_structured_output_leaves_response_format_none() {
        let req = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        };
        let config = test_config();
        let result =
            anthropic_to_openai(req, &config, "default").expect("Transform should succeed");
        assert!(
            result.request.response_format.is_none(),
            "response_format must be None when no output_config.format is present"
        );
    }

    #[test]
    fn test_thinking_block_reconciled_to_previous_reasoning() {
        // Issue #90-B (F4 · ARB L5): a thinking block in the request is lowered to
        // <previous_reasoning> text for the OpenAI/NIM upstream, whether it carries a
        // real Anthropic signature, a NEXUS nexus:v1: provenance token, or none.
        for signature in [
            Some("EqMBrealAnthropicSignaturePayload0123456789".to_string()),
            Some(crate::reasoning::signature::self_provenance("prior reasoning")),
            None,
        ] {
            let message = Message {
                role: "assistant".to_string(),
                content: MessageContent::Blocks(vec![ContentBlock::Thinking {
                    thinking: "prior reasoning".to_string(),
                    signature,
                }]),
                extra: json!({}),
            };
            let req = AnthropicRequest {
                model: "claude-sonnet-4-6".to_string(),
                messages: vec![message],
                max_tokens: 4096,
                temperature: None,
                top_p: None,
                top_k: None,
                stop_sequences: None,
                stream: None,
                tools: None,
                system: None,
                metadata: None,
                extra: json!({}),
            };
            let config = test_config();
            let result =
                anthropic_to_openai(req, &config, "default").expect("Transform should succeed");
            let body = serde_json::to_string(&result.request).expect("serialize request");
            assert!(
                body.contains("<previous_reasoning>") && body.contains("prior reasoning"),
                "thinking must be reconciled to <previous_reasoning> text"
            );
        }
    }

    #[test]
    fn test_durable_mode_emits_text_not_thinking() {
        use crate::models::anthropic::ResponseContent;
        use crate::reasoning::signature::{is_nexus_provenance, SignatureMode};
        use crate::transform::reasoning_response_block;

        // Issue #90-B (F5): durable transports reasoning as visible <thinking> text —
        // no thinking block, so Anthropic-direct never rejects it (no strip-retry).
        match reasoning_response_block("my reasoning".to_string(), SignatureMode::Durable) {
            ResponseContent::Text { text, .. } => {
                assert!(text.contains("<thinking>") && text.contains("my reasoning"));
            }
            _ => panic!("durable mode must emit Text, not a thinking block"),
        }

        // self: thinking block carrying a nexus:v1: provenance signature.
        match reasoning_response_block("my reasoning".to_string(), SignatureMode::SelfProvenance) {
            ResponseContent::Thinking { signature, .. } => {
                assert!(is_nexus_provenance(&signature.expect("self mode signs")));
            }
            _ => panic!("self mode must emit a thinking block"),
        }

        // omit: thinking block, no signature.
        match reasoning_response_block("my reasoning".to_string(), SignatureMode::Omit) {
            ResponseContent::Thinking { signature, .. } => assert_eq!(signature, None),
            _ => panic!("omit mode must emit a thinking block"),
        }
    }

    // =========================================================================
    // PHASE 20: Integration tests for TransformResult
    // =========================================================================

    #[test]
    fn test_transform_result_contains_upstream_name() {
        // Create a config with model map
        let config = test_config_with_model_map();

        // Build a request with a model that exists in the map
        let message = Message {
            role: "user".to_string(),
            content: MessageContent::Text("Hello".to_string()),
            extra: json!({}),
        };

        let req = AnthropicRequest {
            model: "claude-opus-4-6".to_string(), // This should map to bigmodel
            messages: vec![message],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        };

        let result =
            anthropic_to_openai(req, &config, "bigmodel").expect("Transform should succeed");

        // Verify upstream_name is set to "bigmodel"
        assert_eq!(
            result.upstream_name, "bigmodel",
            "Expected upstream_name to be 'bigmodel', got '{}'",
            result.upstream_name
        );
    }

    #[test]
    fn test_transform_result_request_is_valid() {
        let message = Message {
            role: "user".to_string(),
            content: MessageContent::Text("Hello, world!".to_string()),
            extra: json!({}),
        };

        let req = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![message],
            max_tokens: 4096,
            temperature: Some(0.7),
            top_p: None,
            top_k: None,
            stop_sequences: Some(vec!["STOP".to_string()]),
            stream: Some(true),
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        };

        let config = test_config();
        let result =
            anthropic_to_openai(req, &config, "default").expect("Transform should succeed");

        // Verify the request field is a properly constructed OpenAIRequest
        assert!(!result.request.model.is_empty(), "Request model should not be empty");
        assert!(!result.request.messages.is_empty(), "Request messages should not be empty");
        assert_eq!(result.request.max_tokens, Some(4096), "max_tokens should be preserved");
        assert_eq!(result.request.temperature, Some(0.7), "temperature should be preserved");
        assert_eq!(result.request.stream, Some(true), "stream should be preserved");
    }

    // =========================================================================
    // Reasoning normalization tests (normalize_full, formerly sanitize_reasoning)
    // =========================================================================

    #[test]
    fn test_clean_reasoning_passes_through() {
        let input = "Let me analyze this code structure and understand the architecture.";
        assert_eq!(normalize_full(input), input);
    }

    #[test]
    fn test_kimi_clean_reasoning() {
        let input = "I need to check the configuration files first, then analyze the proxy logic for any issues.";
        assert_eq!(normalize_full(input), input);
    }

    #[test]
    fn test_glm5_previous_reasoning_with_tool_calls() {
        let input = r#"Let me check that docs file and also look at the service file to see </previous_reasoning><tool_call>Read<arg_key>file</arg_key></tool_call>"#;
        let expected = "Let me check that docs file and also look at the service file to see";
        assert_eq!(normalize_full(input), expected);
    }

    #[test]
    fn test_tool_call_without_previous_reasoning() {
        let input = "Some reasoning text<tool_call>Read<arg_key>file</arg_key></tool_call>";
        let expected = "Some reasoning text";
        assert_eq!(normalize_full(input), expected);
    }

    #[test]
    fn test_unclosed_tool_call() {
        let input = "Valid reasoning here<tool_call>Read<arg_key>file";
        let expected = "Valid reasoning here";
        assert_eq!(normalize_full(input), expected);
    }

    #[test]
    fn test_stray_xml_tags() {
        let input = "<previous_reasoning>Some thinking with <arg_key>stray</arg_key> tags";
        let expected = "Some thinking with stray tags";
        assert_eq!(normalize_full(input), expected);
    }

    #[test]
    fn test_empty_reasoning_after_sanitization() {
        let input = "</previous_reasoning><tool_call>Read</tool_call>";
        assert_eq!(normalize_full(input), "");
    }

    #[test]
    fn test_empty_input() {
        assert_eq!(normalize_full(""), "");
    }

    #[test]
    fn test_preserves_normal_angle_brackets() {
        let input = "The value should be x > 5 and y < 10";
        assert_eq!(normalize_full(input), input);
    }

    // =========================================================================
    // Tests for openai_to_anthropic token scaling
    // =========================================================================

    #[test]
    fn test_openai_to_anthropic_no_scaling() {
        use crate::models::openai::OpenAIResponse;
        use crate::transform::openai_to_anthropic;

        let openai_response = OpenAIResponse {
            id: "test-id".to_string(),
            object: "test-object".to_string(),
            created: 1234567890,
            model: "gpt-4".to_string(),
            system_fingerprint: None,
            service_tier: None,
            choices: vec![crate::models::openai::Choice {
                index: 0,
                message: crate::models::openai::ChoiceMessage {
                    role: "assistant".to_string(),
                    content: Some(json!("Test response")),
                    tool_calls: None,
                    reasoning_content: None,
                    reasoning: None,
                    function_call: None,
                    refusal: None,
                    audio: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(crate::models::openai::Usage {
                prompt_tokens: 100,
                completion_tokens: 50,
                total_tokens: 150,
                prompt_tokens_details: None,
            }),
        };

        // Test with None scaling - should pass through raw tokens
        let result = openai_to_anthropic(openai_response, "claude-sonnet-4-6", None).unwrap();
        assert_eq!(result.usage.input_tokens, 100);
        assert_eq!(result.usage.output_tokens, 50);
    }

    #[test]
    fn test_openai_to_anthropic_scaling_branch1() {
        use crate::models::openai::OpenAIResponse;
        use crate::proxy::token_scaling::TokenScalingParams;
        use crate::transform::openai_to_anthropic;

        let openai_response = OpenAIResponse {
            id: "test-id".to_string(),
            object: "test-object".to_string(),
            created: 1234567890,
            model: "gpt-4".to_string(),
            system_fingerprint: None,
            service_tier: None,
            choices: vec![crate::models::openai::Choice {
                index: 0,
                message: crate::models::openai::ChoiceMessage {
                    role: "assistant".to_string(),
                    content: Some(json!("Test response")),
                    tool_calls: None,
                    reasoning_content: None,
                    reasoning: None,
                    function_call: None,
                    refusal: None,
                    audio: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(crate::models::openai::Usage {
                prompt_tokens: 50000,
                completion_tokens: 4000,
                total_tokens: 54000,
                prompt_tokens_details: None,
            }),
        };

        // Test with scaling parameters that trigger Branch 1 (context_limit < cc_context_window)
        let scaling_params =
            TokenScalingParams { context_limit: 100_000, cc_context_window: 200_000 };

        let result =
            openai_to_anthropic(openai_response, "claude-sonnet-4-6", Some(scaling_params))
                .unwrap();
        // Should be scaled: 50000 * (200000/100000) = 100000, 4000 * (200000/100000) = 8000
        assert_eq!(result.usage.input_tokens, 100000);
        assert_eq!(result.usage.output_tokens, 8000);
    }

    #[test]
    fn test_openai_to_anthropic_scaling_branch2() {
        use crate::models::openai::OpenAIResponse;
        use crate::proxy::token_scaling::TokenScalingParams;
        use crate::transform::openai_to_anthropic;

        let openai_response = OpenAIResponse {
            id: "test-id".to_string(),
            object: "test-object".to_string(),
            created: 1234567890,
            model: "gpt-4".to_string(),
            system_fingerprint: None,
            service_tier: None,
            choices: vec![crate::models::openai::Choice {
                index: 0,
                message: crate::models::openai::ChoiceMessage {
                    role: "assistant".to_string(),
                    content: Some(json!("Test response")),
                    tool_calls: None,
                    reasoning_content: None,
                    reasoning: None,
                    function_call: None,
                    refusal: None,
                    audio: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(crate::models::openai::Usage {
                prompt_tokens: 100000,
                completion_tokens: 4000,
                total_tokens: 104000,
                prompt_tokens_details: None,
            }),
        };

        // Test with scaling parameters that trigger Branch 2 (context_limit >= cc_context_window)
        let scaling_params = TokenScalingParams {
            context_limit: 200_000, // Equal to cc_context_window, so no scaling
            cc_context_window: 200_000,
        };

        let result =
            openai_to_anthropic(openai_response, "claude-sonnet-4-6", Some(scaling_params))
                .unwrap();
        // Should NOT be scaled - tokens should pass through as-is
        assert_eq!(result.usage.input_tokens, 100000);
        assert_eq!(result.usage.output_tokens, 4000);
    }

    // =========================================================================
    // Issue #35 F9: Conditional chat_template_kwargs gating tests
    // =========================================================================

    #[test]
    fn test_chat_template_kwargs_sent_to_nim() {
        // With default NIM type, chat_template_kwargs should be included
        let message = Message {
            role: "user".to_string(),
            content: MessageContent::Text("Hello".to_string()),
            extra: json!({}),
        };

        let req = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![message],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        };

        let config = test_config(); // global NIM
        let result =
            anthropic_to_openai(req, &config, "default").expect("Transform should succeed");
        assert!(
            result.request.chat_template_kwargs.is_some(),
            "chat_template_kwargs should be present for NIM upstream"
        );
    }

    #[test]
    fn test_chat_template_kwargs_not_sent_to_anthropic() {
        // With Anthropic type, chat_template_kwargs should NOT be included
        let mut config = test_config();
        config.upstream_type = crate::config::UpstreamType::Anthropic;

        let message = Message {
            role: "user".to_string(),
            content: MessageContent::Text("Hello".to_string()),
            extra: json!({}),
        };

        let req = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![message],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        };

        let result =
            anthropic_to_openai(req, &config, "default").expect("Transform should succeed");
        assert!(
            result.request.chat_template_kwargs.is_none(),
            "chat_template_kwargs should NOT be present for Anthropic upstream"
        );
    }

    #[test]
    fn test_chat_template_kwargs_not_sent_to_openai() {
        // With OpenAI type, chat_template_kwargs should NOT be included
        let mut config = test_config();
        config.upstream_type = crate::config::UpstreamType::OpenAI;

        let message = Message {
            role: "user".to_string(),
            content: MessageContent::Text("Hello".to_string()),
            extra: json!({}),
        };

        let req = AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![message],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        };

        let result =
            anthropic_to_openai(req, &config, "default").expect("Transform should succeed");
        assert!(
            result.request.chat_template_kwargs.is_none(),
            "chat_template_kwargs should NOT be present for OpenAI upstream"
        );
    }

    // =========================================================================
    // Issue #35 F10: Edge case test for chat_template_kwargs per-route
    // =========================================================================

    #[test]
    fn test_chat_template_kwargs_per_route_nim_default_anthropic_bigmodel() {
        // Global=NIM but bigmodel=Anthropic -> request to bigmodel should NOT have chat_template_kwargs
        let mut config = test_config_with_model_map();
        // Set bigmodel upstream to Anthropic type
        config
            .upstreams
            .get_mut("bigmodel")
            .expect("bigmodel upstream should exist")
            .upstream_type = Some(crate::config::UpstreamType::Anthropic);
        config.upstream_type = crate::config::UpstreamType::NIM; // global NIM

        let message = Message {
            role: "user".to_string(),
            content: MessageContent::Text("Hello".to_string()),
            extra: json!({}),
        };

        let req = AnthropicRequest {
            model: "claude-opus-4-6".to_string(), // maps to bigmodel
            messages: vec![message],
            max_tokens: 4096,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: None,
            extra: json!({}),
        };

        let result =
            anthropic_to_openai(req, &config, "bigmodel").expect("Transform should succeed");
        assert!(
            result.request.chat_template_kwargs.is_none(),
            "chat_template_kwargs should NOT be present when upstream is Anthropic even if global is NIM"
        );
    }

    // ── Issue #105: model family fallback for unmapped newer CC ids ──
    fn family_map() -> HashMap<String, ModelRoute> {
        let mut m = HashMap::new();
        m.insert(
            "claude-opus-4-5".to_string(),
            ModelRoute {
                upstream_name: "default".into(),
                target_model: "old/opus".into(),
                thinking_mechanism: None,
            },
        );
        m.insert(
            "claude-opus-4-6".to_string(),
            ModelRoute {
                upstream_name: "default".into(),
                target_model: "z-ai/glm-5.1".into(),
                thinking_mechanism: None,
            },
        );
        m.insert(
            "claude-sonnet-4-6".to_string(),
            ModelRoute {
                upstream_name: "default".into(),
                target_model: "moonshotai/kimi-k2.6".into(),
                thinking_mechanism: None,
            },
        );
        m
    }

    #[test]
    fn model_tier_detects_known_families() {
        use crate::transform::model_tier;
        assert_eq!(model_tier("claude-opus-4-8"), Some("opus"));
        assert_eq!(model_tier("claude-sonnet-4-5"), Some("sonnet"));
        assert_eq!(model_tier("claude-haiku-4-5"), Some("haiku"));
        assert_eq!(model_tier("claude-3-opus-20240229"), Some("opus"));
        // Constrained to real claude ids (Issue #105 / CodeRabbit): no false positives.
        assert_eq!(model_tier("gpt-4o"), None);
        assert_eq!(model_tier("some-sonnet-engine"), None, "non-claude id must not reroute");
        assert_eq!(model_tier("CLAUDE-OPUS-4-8"), Some("opus"), "case-insensitive");
    }

    #[test]
    fn family_fallback_routes_unmapped_opus_to_newest_configured_opus() {
        use crate::transform::best_family_match;
        let map = family_map();
        let (matched, route) =
            best_family_match("claude-opus-4-8", &map).expect("opus family must match");
        assert_eq!(matched, "claude-opus-4-6", "should prefer the lexically-newest opus");
        assert_eq!(route.target_model, "z-ai/glm-5.1");
    }

    #[test]
    fn family_fallback_routes_unmapped_sonnet_to_configured_sonnet() {
        use crate::transform::best_family_match;
        let map = family_map();
        let (matched, route) =
            best_family_match("claude-sonnet-4-5", &map).expect("sonnet family must match");
        assert_eq!(matched, "claude-sonnet-4-6");
        assert_eq!(route.target_model, "moonshotai/kimi-k2.6");
    }

    #[test]
    fn family_fallback_none_for_unknown_tier() {
        use crate::transform::best_family_match;
        assert!(best_family_match("gpt-4o", &family_map()).is_none());
    }

    #[test]
    fn family_fallback_prefers_clean_version_over_dated_snapshot() {
        use crate::transform::best_family_match;
        let mut map = HashMap::new();
        map.insert(
            "claude-opus-4-20250115".to_string(),
            ModelRoute {
                upstream_name: "default".into(),
                target_model: "dated/opus".into(),
                thinking_mechanism: None,
            },
        );
        map.insert(
            "claude-opus-4-6".to_string(),
            ModelRoute {
                upstream_name: "default".into(),
                target_model: "z-ai/glm-5.1".into(),
                thinking_mechanism: None,
            },
        );
        let (matched, _) = best_family_match("claude-opus-4-8", &map).unwrap();
        assert_eq!(matched, "claude-opus-4-6", "clean dotted version sorts above dated snapshot");
    }

    // === Issue #40: Cache token pass-through tests ===

    /// Helper: build an OpenAIResponse with configurable usage and optional cache info.
    fn make_openai_response_with_cache(
        prompt_tokens: u32,
        completion_tokens: u32,
        cached_tokens: Option<u32>,
    ) -> crate::models::openai::OpenAIResponse {
        crate::models::openai::OpenAIResponse {
            id: "test-cache".to_string(),
            object: "chat.completion".to_string(),
            created: 1234567890,
            model: "gpt-4".to_string(),
            system_fingerprint: None,
            service_tier: None,
            choices: vec![crate::models::openai::Choice {
                index: 0,
                message: crate::models::openai::ChoiceMessage {
                    role: "assistant".to_string(),
                    content: Some(json!("Test")),
                    tool_calls: None,
                    reasoning_content: None,
                    reasoning: None,
                    function_call: None,
                    refusal: None,
                    audio: None,
                },
                finish_reason: Some("stop".to_string()),
            }],
            usage: Some(crate::models::openai::Usage {
                prompt_tokens,
                completion_tokens,
                total_tokens: prompt_tokens + completion_tokens,
                prompt_tokens_details: cached_tokens
                    .map(|c| crate::models::openai::PromptTokensDetails { cached_tokens: c }),
            }),
        }
    }

    #[test]
    fn test_cache_tokens_no_details_returns_zero() {
        use crate::transform::openai_to_anthropic;
        let resp = make_openai_response_with_cache(100, 50, None);
        let result = openai_to_anthropic(resp, "claude-sonnet-4-6", None).unwrap();
        assert_eq!(result.usage.input_tokens, 100);
        assert_eq!(result.usage.output_tokens, 50);
        assert_eq!(result.usage.cache_read_input_tokens, Some(0));
        assert_eq!(result.usage.cache_creation_input_tokens, Some(0));
    }

    #[test]
    fn test_cache_tokens_passthrough_no_scaling() {
        use crate::transform::openai_to_anthropic;
        // 100 total prompt tokens, 80 cached -> 20 fresh
        let resp = make_openai_response_with_cache(100, 50, Some(80));
        let result = openai_to_anthropic(resp, "claude-sonnet-4-6", None).unwrap();
        assert_eq!(result.usage.input_tokens, 20, "fresh (non-cached) tokens");
        assert_eq!(result.usage.output_tokens, 50);
        assert_eq!(result.usage.cache_read_input_tokens, Some(80), "cached tokens");
        assert_eq!(result.usage.cache_creation_input_tokens, Some(0));
    }

    #[test]
    fn test_cache_tokens_passthrough_with_scaling() {
        use crate::proxy::token_scaling::TokenScalingParams;
        use crate::transform::openai_to_anthropic;
        // upstream 100K context, CC 200K -> 2x scaling
        let scaling =
            Some(TokenScalingParams { context_limit: 100_000, cc_context_window: 200_000 });
        // 1000 total prompt, 800 cached -> 200 fresh
        let resp = make_openai_response_with_cache(1000, 200, Some(800));
        let result = openai_to_anthropic(resp, "claude-sonnet-4-6", scaling).unwrap();
        // 2x scaling: fresh 200->400, cached 800->1600, output 200->400
        assert_eq!(result.usage.input_tokens, 400, "scaled fresh tokens");
        assert_eq!(result.usage.output_tokens, 400, "scaled output tokens");
        assert_eq!(result.usage.cache_read_input_tokens, Some(1600), "scaled cached tokens");
    }

    #[test]
    fn test_cache_tokens_zero_cached_with_scaling() {
        use crate::proxy::token_scaling::TokenScalingParams;
        use crate::transform::openai_to_anthropic;
        let scaling =
            Some(TokenScalingParams { context_limit: 100_000, cc_context_window: 200_000 });
        // 0 cached -> same as before (no extra scale call)
        let resp = make_openai_response_with_cache(1000, 200, Some(0));
        let result = openai_to_anthropic(resp, "claude-sonnet-4-6", scaling).unwrap();
        assert_eq!(result.usage.input_tokens, 2000);
        assert_eq!(result.usage.output_tokens, 400);
        assert_eq!(result.usage.cache_read_input_tokens, Some(0));
    }

    #[test]
    fn test_cache_tokens_cached_exceeds_total_clamped() {
        use crate::transform::openai_to_anthropic;
        // Edge case: cached > prompt_tokens (shouldn't happen but handle gracefully)
        let resp = make_openai_response_with_cache(50, 20, Some(100));
        let result = openai_to_anthropic(resp, "claude-sonnet-4-6", None).unwrap();
        // Clamped: cached = min(100, 50) = 50, fresh = 50 - 50 = 0
        assert_eq!(result.usage.input_tokens, 0, "all tokens counted as cached");
        assert_eq!(result.usage.cache_read_input_tokens, Some(50), "clamped to prompt_tokens");
    }

    // =========================================================================
    // COR-19: stop_reason priority + tool-argument integrity
    // =========================================================================

    /// One assistant tool call, as an OpenAI-shaped response.
    fn tool_call_response(
        arguments: &str,
        finish_reason: Option<&str>,
    ) -> crate::models::openai::OpenAIResponse {
        crate::models::openai::OpenAIResponse {
            id: "test-tool".to_string(),
            object: "chat.completion".to_string(),
            created: 0,
            model: "gpt-4".to_string(),
            system_fingerprint: None,
            service_tier: None,
            choices: vec![crate::models::openai::Choice {
                index: 0,
                message: crate::models::openai::ChoiceMessage {
                    role: "assistant".to_string(),
                    content: None,
                    tool_calls: Some(vec![crate::models::openai::ToolCall {
                        id: "call_1".to_string(),
                        call_type: "function".to_string(),
                        function: crate::models::openai::FunctionCall {
                            name: "Bash".to_string(),
                            arguments: arguments.to_string(),
                        },
                    }]),
                    reasoning_content: None,
                    reasoning: None,
                    function_call: None,
                    refusal: None,
                    audio: None,
                },
                finish_reason: finish_reason.map(str::to_string),
            }],
            usage: None,
        }
    }

    #[test]
    fn stop_reason_length_wins_over_tool_calls() {
        use crate::transform::map_stop_reason;
        // A truncated turn is reported as max_tokens even when a tool call was emitted:
        // its arguments may be incomplete, so CC must not execute it as a full turn.
        assert_eq!(map_stop_reason(Some("length"), true).as_deref(), Some("max_tokens"));
        assert_eq!(map_stop_reason(Some("length"), false).as_deref(), Some("max_tokens"));
    }

    #[test]
    fn stop_reason_tool_use_when_not_truncated() {
        use crate::transform::map_stop_reason;
        assert_eq!(map_stop_reason(Some("tool_calls"), true).as_deref(), Some("tool_use"));
        assert_eq!(map_stop_reason(Some("stop"), true).as_deref(), Some("tool_use"));
        assert_eq!(map_stop_reason(Some("stop"), false).as_deref(), Some("end_turn"));
        assert_eq!(map_stop_reason(None, false), None);
    }

    #[test]
    fn truncated_turn_with_tool_call_reports_max_tokens() {
        use crate::transform::openai_to_anthropic;
        let resp = openai_to_anthropic(
            tool_call_response(r#"{"command":"ls"}"#, Some("length")),
            "claude-sonnet-4-6",
            None,
        )
        .expect("valid tool call still transforms");
        assert_eq!(
            resp.stop_reason.as_deref(),
            Some("max_tokens"),
            "length must win over the tool call so CC continues instead of executing a partial call"
        );
    }

    #[test]
    fn invalid_tool_arguments_are_an_explicit_error_not_empty_input() {
        use crate::error::ProxyError;
        use crate::transform::openai_to_anthropic;
        let err = openai_to_anthropic(
            tool_call_response("{not valid json", Some("tool_calls")),
            "claude-sonnet-4-6",
            None,
        )
        .expect_err("invalid arguments must not silently become {}");
        match err {
            ProxyError::Transform(msg) => {
                assert!(msg.contains("invalid JSON arguments"), "unexpected message: {msg}");
                assert!(msg.contains("Bash"), "must name the offending tool: {msg}");
            }
            other => panic!("expected Transform error, got {other:?}"),
        }
    }

    #[test]
    fn valid_tool_arguments_are_parsed_into_input() {
        use crate::models::anthropic::ResponseContent;
        use crate::transform::openai_to_anthropic;
        let resp = openai_to_anthropic(
            tool_call_response(r#"{"command":"ls -la"}"#, Some("tool_calls")),
            "claude-sonnet-4-6",
            None,
        )
        .expect("valid arguments transform");
        assert_eq!(resp.stop_reason.as_deref(), Some("tool_use"));
        match &resp.content[0] {
            ResponseContent::ToolUse { input, .. } => assert_eq!(input["command"], "ls -la"),
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    #[test]
    fn empty_tool_arguments_are_the_documented_empty_object() {
        use crate::models::anthropic::ResponseContent;
        use crate::transform::openai_to_anthropic;
        // Empty string is the OpenAI convention for a no-argument tool call: `{}` is
        // explicit here, unlike an unparseable payload which now errors.
        let resp = openai_to_anthropic(tool_call_response("", Some("tool_calls")), "m", None)
            .expect("empty arguments are accepted as {}");
        match &resp.content[0] {
            ResponseContent::ToolUse { input, .. } => assert_eq!(input, &json!({})),
            other => panic!("expected tool_use, got {other:?}"),
        }
    }

    // =========================================================================
    // COR-14: per-dialect forwarding policy
    // =========================================================================

    /// Request carrying every Anthropic-native knob the dialect policy gates.
    fn request_with_dialect_knobs() -> AnthropicRequest {
        AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![Message {
                role: "user".to_string(),
                content: MessageContent::Blocks(vec![ContentBlock::Text {
                    text: "hi".to_string(),
                    cache_control: Some(json!({"type": "ephemeral"})),
                }]),
                extra: json!({}),
            }],
            max_tokens: 64,
            temperature: None,
            top_p: None,
            top_k: Some(7),
            stop_sequences: None,
            stream: None,
            tools: None,
            system: None,
            metadata: Some(json!({"user_id": "user-secret-123"})),
            extra: json!({"context_management": {"edits": [{"type": "clear_tool_uses_20250919"}]}}),
        }
    }

    #[test]
    fn dialect_capability_matrix_is_explicit() {
        use crate::config::UpstreamType;
        use crate::transform::dialect_capabilities;

        let anthropic = dialect_capabilities(UpstreamType::Anthropic);
        assert!(
            anthropic.cache_control
                && anthropic.top_k
                && anthropic.metadata
                && anthropic.context_management
        );

        let nim = dialect_capabilities(UpstreamType::NIM);
        assert!(nim.top_k, "NIM accepts top_k");
        assert!(!nim.cache_control && !nim.metadata && !nim.context_management);

        let openai = dialect_capabilities(UpstreamType::OpenAI);
        assert!(
            !openai.cache_control
                && !openai.top_k
                && !openai.metadata
                && !openai.context_management
        );

        let openrouter = dialect_capabilities(UpstreamType::OpenRouter);
        assert!(openrouter.top_k);
        assert!(
            !openrouter.cache_control && !openrouter.metadata && !openrouter.context_management
        );
    }

    #[test]
    fn anthropic_dialect_forwards_all_anthropic_knobs() {
        let mut config = test_config();
        config.upstream_type = crate::config::UpstreamType::Anthropic;

        let result = anthropic_to_openai(request_with_dialect_knobs(), &config, "default")
            .expect("transform");
        let body = serde_json::to_value(result.request).expect("serialize request");

        assert_eq!(body["top_k"], 7);
        assert_eq!(body["metadata"]["user_id"], "user-secret-123");
        assert_eq!(body["context_management"]["edits"][0]["type"], "clear_tool_uses_20250919");
        assert_eq!(body["messages"][0]["cache_control"]["type"], "ephemeral");
    }

    #[test]
    fn openai_dialect_discards_unsupported_anthropic_knobs() {
        let mut config = test_config();
        config.upstream_type = crate::config::UpstreamType::OpenAI;

        let result = anthropic_to_openai(request_with_dialect_knobs(), &config, "default")
            .expect("transform");
        let body = serde_json::to_value(result.request).expect("serialize request");

        assert!(body.get("top_k").is_none());
        assert!(body.get("metadata").is_none(), "metadata must not be forwarded to OpenAI");
        assert!(body.get("context_management").is_none());
        assert!(body["messages"][0].get("cache_control").is_none());
    }

    #[test]
    fn nim_dialect_forwards_only_top_k() {
        let config = test_config(); // NIM by default

        let result = anthropic_to_openai(request_with_dialect_knobs(), &config, "default")
            .expect("transform");
        let body = serde_json::to_value(result.request).expect("serialize request");

        assert_eq!(body["top_k"], 7, "NIM accepts top_k");
        assert!(body.get("metadata").is_none());
        assert!(body.get("context_management").is_none());
        assert!(body["messages"][0].get("cache_control").is_none());
    }

    #[test]
    fn discard_diagnostic_names_field_and_dialect_but_no_value() {
        use crate::config::UpstreamType;
        use crate::transform::discard_diagnostic_message;

        let msg = discard_diagnostic_message("metadata", UpstreamType::OpenAI);
        assert!(msg.contains("metadata"));
        assert!(msg.contains("openai"));
        assert!(msg.contains("discarded"));
        // The helper receives only the field name: no metadata value can ever appear.
        assert!(!msg.contains("user-secret-123"));
    }

    // =========================================================================
    // COR-25: IR-backed lowering to OpenAI
    // =========================================================================

    fn ir_message(role: &str, blocks: Vec<crate::ir::IrContent>) -> crate::ir::IrMessage {
        crate::ir::IrMessage {
            role: crate::ir::IrRole::from_wire(role),
            content: crate::ir::IrMessageContent::Blocks(blocks),
            extra: json!({}),
        }
    }

    fn text(text: &str) -> crate::ir::IrContent {
        crate::ir::IrContent::Text { text: text.to_string(), cache_control: None }
    }

    fn lower(
        msg: &crate::ir::IrMessage,
    ) -> (Vec<crate::models::openai::Message>, Vec<crate::ir::IrLoss>) {
        use crate::config::UpstreamType;
        use crate::transform::{dialect_capabilities, lower_message_to_openai};
        let upstream = UpstreamType::NIM;
        lower_message_to_openai(msg, dialect_capabilities(upstream), upstream).expect("lower")
    }

    #[test]
    fn tool_result_keeps_its_position_relative_to_text() {
        let msg = ir_message(
            "user",
            vec![
                text("before"),
                crate::ir::IrContent::ToolResult {
                    tool_use_id: "toolu_1".to_string(),
                    content: crate::ir::IrToolResultContent::Text("result".to_string()),
                    is_error: None,
                },
                text("after"),
            ],
        );

        let (messages, losses) = lower(&msg);

        assert_eq!(messages.len(), 3, "segments stay in order: {messages:?}");
        assert_eq!(messages[0].role, "user");
        assert_eq!(messages[1].role, "tool");
        assert_eq!(messages[1].tool_call_id.as_deref(), Some("toolu_1"));
        assert_eq!(messages[2].role, "user");
        let rendered = serde_json::to_string(&messages).unwrap();
        let before = rendered.find("before").unwrap();
        let result = rendered.find("result").unwrap();
        let after = rendered.find("after").unwrap();
        assert!(before < result && result < after, "order must match the request: {rendered}");
        assert!(losses.is_empty());
    }

    #[test]
    fn unknown_block_is_reported_not_dropped_silently() {
        let unknown = crate::ir::IrContent::Unknown(json!({
            "type": "server_tool_use", "id": "srvtoolu_1", "name": "web_fetch", "input": {}
        }));
        let msg = ir_message("assistant", vec![text("kept"), unknown, text("also kept")]);

        let (messages, losses) = lower(&msg);

        assert_eq!(
            losses,
            vec![crate::ir::IrLoss::UnknownBlock { block_type: "server_tool_use".to_string() }]
        );
        let rendered = serde_json::to_string(&messages).unwrap();
        assert!(rendered.contains("kept") && rendered.contains("also kept"));
    }

    #[test]
    fn image_inside_tool_result_is_reported_as_loss() {
        let msg = ir_message(
            "user",
            vec![crate::ir::IrContent::ToolResult {
                tool_use_id: "toolu_1".to_string(),
                content: crate::ir::IrToolResultContent::Blocks(vec![
                    text("captured: "),
                    crate::ir::IrContent::Image {
                        source: crate::ir::IrImageSource {
                            source_type: "base64".to_string(),
                            media_type: "image/png".to_string(),
                            data: "aW1n".to_string(),
                        },
                    },
                ]),
                is_error: Some(true),
            }],
        );

        let (messages, losses) = lower(&msg);

        assert_eq!(messages.len(), 1);
        assert_eq!(
            messages[0].content.as_ref().map(|c| serde_json::to_string(c).unwrap()),
            Some("\"captured: \"".to_string()),
            "text is kept, the image is not silently turned into text"
        );
        assert!(losses.contains(&crate::ir::IrLoss::ToolResultImage));
        assert!(losses.contains(&crate::ir::IrLoss::ToolResultIsError));
    }

    #[test]
    fn tool_result_owner_is_never_reassigned() {
        // A tool_result between two tool_use blocks must stay attached to its own id.
        let msg = ir_message(
            "assistant",
            vec![
                crate::ir::IrContent::ToolUse {
                    id: "call_a".to_string(),
                    name: "Bash".to_string(),
                    input: json!({"cmd": "a"}),
                },
                crate::ir::IrContent::ToolResult {
                    tool_use_id: "call_b".to_string(),
                    content: crate::ir::IrToolResultContent::Text("b result".to_string()),
                    is_error: None,
                },
                crate::ir::IrContent::ToolUse {
                    id: "call_c".to_string(),
                    name: "Bash".to_string(),
                    input: json!({"cmd": "c"}),
                },
            ],
        );

        let (messages, _) = lower(&msg);

        let ids: Vec<(String, Vec<String>)> = messages
            .iter()
            .map(|m| {
                (
                    m.role.clone(),
                    m.tool_calls
                        .as_ref()
                        .map(|calls| calls.iter().map(|c| c.id.clone()).collect())
                        .unwrap_or_else(|| vec![m.tool_call_id.clone().unwrap_or_default()]),
                )
            })
            .collect();
        assert_eq!(ids[0], ("assistant".to_string(), vec!["call_a".to_string()]));
        assert_eq!(ids[1], ("tool".to_string(), vec!["call_b".to_string()]));
        assert_eq!(ids[2], ("assistant".to_string(), vec!["call_c".to_string()]));
    }

    // =========================================================================
    // COR-07: golden fixtures for the OpenAI Chat Completions adapter
    // =========================================================================

    fn chat_fixture(name: &str) -> serde_json::Value {
        let raw = match name {
            "chat_request.anthropic.json" => {
                include_str!("adapters/fixtures/chat_request.anthropic.json")
            }
            "chat_request.openai.golden.json" => {
                include_str!("adapters/fixtures/chat_request.openai.golden.json")
            }
            "chat_response.openai.json" => {
                include_str!("adapters/fixtures/chat_response.openai.json")
            }
            "chat_response.anthropic.golden.json" => {
                include_str!("adapters/fixtures/chat_response.anthropic.golden.json")
            }
            other => panic!("no Chat fixture named {other}"),
        };
        serde_json::from_str(raw).expect("fixture is valid JSON")
    }

    /// NIM upstream with one route so the request golden is fully deterministic.
    fn chat_fixture_config() -> Config {
        let mut config = test_config();
        config.model_map.insert(
            "claude-sonnet-4-6".to_string(),
            ModelRoute {
                upstream_name: "default".to_string(),
                target_model: "test-model".to_string(),
                thinking_mechanism: None,
            },
        );
        config
    }

    #[test]
    fn chat_request_fixture_matches_the_golden_openai_request() {
        let req: AnthropicRequest =
            serde_json::from_value(chat_fixture("chat_request.anthropic.json"))
                .expect("fixture is a valid Anthropic request");

        let result = anthropic_to_openai(req, &chat_fixture_config(), "default")
            .expect("transform succeeds");
        let body = serde_json::to_value(&result.request).expect("serialize request");

        assert_eq!(body, chat_fixture("chat_request.openai.golden.json"));
    }

    /// Replace NEXUS provenance tokens (HMAC over a per-process secret) so the golden
    /// compares structure while the signature stays non-deterministic by design.
    fn normalize_provenance(value: &mut serde_json::Value) {
        match value {
            serde_json::Value::String(s) if s.starts_with("nexus:v1:") => {
                *s = "<provenance>".to_string();
            }
            serde_json::Value::Array(items) => items.iter_mut().for_each(normalize_provenance),
            serde_json::Value::Object(map) => map.values_mut().for_each(normalize_provenance),
            _ => {}
        }
    }

    #[test]
    fn chat_response_fixture_matches_the_golden_anthropic_response() {
        use crate::transform::openai_to_anthropic_with_losses;

        let upstream: crate::models::openai::OpenAIResponse =
            serde_json::from_value(chat_fixture("chat_response.openai.json"))
                .expect("fixture is a valid Chat Completions response");

        let (response, losses) =
            openai_to_anthropic_with_losses(upstream, "claude-sonnet-4-6", None)
                .expect("response adapts");

        let mut actual = serde_json::to_value(&response).expect("serialize response");
        normalize_provenance(&mut actual);
        assert_eq!(actual, chat_fixture("chat_response.anthropic.golden.json"));

        let mut labels: Vec<_> = losses.iter().map(|l| l.label()).collect();
        labels.sort_unstable();
        assert_eq!(labels, vec!["citations", "extra_choices"]);
    }
}
