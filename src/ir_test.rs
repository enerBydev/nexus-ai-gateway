#[cfg(test)]
mod tests {
    use crate::ir::*;
    use crate::models::anthropic::AnthropicRequest;
    use serde_json::json;

    /// A request exercising every block kind, plus blocks the proxy used to drop:
    /// an unknown/future block at top level and image + unknown blocks inside a
    /// tool_result.
    fn rich_request_json() -> serde_json::Value {
        json!({
            "model": "claude-sonnet-4-6",
            "max_tokens": 4096,
            "temperature": 0.5,
            "top_k": 7,
            "stream": true,
            "metadata": {"user_id": "u-1"},
            "thinking": {"type": "enabled", "budget_tokens": 1024},
            "system": [
                {"type": "text", "text": "first system block"},
                {"type": "text", "text": "cached block", "cache_control": {"type": "ephemeral"}}
            ],
            "tools": [
                {"name": "Bash", "description": "run", "input_schema": {"type": "object"}},
                {"name": "web_search", "type": "web_search_20250305"}
            ],
            "messages": [
                {"role": "user", "content": "plain text message", "custom_message_field": {"x": 1}},
                {"role": "user", "content": [
                    {"type": "text", "text": "before"},
                    {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aGVsbG8="}},
                    {"type": "text", "text": "after", "cache_control": {"type": "ephemeral"}}
                ]},
                {"role": "assistant", "content": [
                    {"type": "thinking", "thinking": "prior reasoning", "signature": "nexus:v1:abc"},
                    {"type": "text", "text": "calling a tool"},
                    {"type": "tool_use", "id": "toolu_1", "name": "Bash", "input": {"cmd": "ls"}},
                    {"type": "server_tool_use", "id": "srvtoolu_1", "name": "web_fetch", "input": {"url": "https://example.com"}}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_1", "is_error": true, "content": [
                        {"type": "text", "text": "line 1"},
                        {"type": "image", "source": {"type": "base64", "media_type": "image/png", "data": "aW1n"}},
                        {"type": "web_fetch_tool_result", "tool_use_id": "srvtoolu_1", "content": {"type": "web_fetch_result"}},
                        {"type": "text", "text": "line 2"}
                    ]},
                    {"type": "text", "text": "trailing text after the tool result"}
                ]},
                {"role": "user", "content": [
                    {"type": "tool_result", "tool_use_id": "toolu_2", "content": "plain string result"}
                ]}
            ]
        })
    }

    fn parse(v: serde_json::Value) -> AnthropicRequest {
        serde_json::from_value(v).expect("fixture must be a valid AnthropicRequest")
    }

    fn to_json(req: &AnthropicRequest) -> serde_json::Value {
        serde_json::to_value(req).expect("request serializes")
    }

    #[test]
    fn anthropic_round_trip_is_lossless() {
        let original = parse(rich_request_json());

        let back = round_trip_anthropic(&original);

        // Compare against the *typed* original: serde defaults (e.g. a missing
        // input_schema -> null) are applied at parse time, before the IR exists.
        assert_eq!(
            to_json(&back),
            to_json(&original),
            "Anthropic -> IR -> Anthropic must preserve every field and block"
        );
    }

    #[test]
    fn block_order_is_preserved() {
        let req = parse(rich_request_json());
        let ir = IrRequest::from(&req);

        let kinds: Vec<&str> = match &ir.messages[2].content {
            IrMessageContent::Blocks(blocks) => blocks.iter().map(IrContent::kind).collect(),
            other => panic!("expected blocks, got {other:?}"),
        };
        assert_eq!(kinds, vec!["thinking", "text", "tool_use", "server_tool_use"]);
    }

    #[test]
    fn unknown_block_is_kept_verbatim() {
        let req = parse(rich_request_json());
        let ir = IrRequest::from(&req);
        let blocks = ir.messages[2].content.blocks();

        match blocks.last().expect("has blocks") {
            IrContent::Unknown(raw) => {
                assert_eq!(raw["type"], "server_tool_use");
                assert_eq!(raw["id"], "srvtoolu_1");
                assert_eq!(raw["input"]["url"], "https://example.com");
            }
            other => panic!("expected unknown block, got {other:?}"),
        }
    }

    #[test]
    fn image_inside_tool_result_is_preserved() {
        let req = parse(rich_request_json());
        let ir = IrRequest::from(&req);

        let tool_result = match &ir.messages[3].content {
            IrMessageContent::Blocks(blocks) => blocks
                .iter()
                .find_map(|b| match b {
                    IrContent::ToolResult { content, .. } => Some(content),
                    _ => None,
                })
                .expect("tool_result present"),
            other => panic!("expected blocks, got {other:?}"),
        };

        match tool_result {
            IrToolResultContent::Blocks(blocks) => {
                assert_eq!(blocks.len(), 4, "text, image, unknown and text all survive");
                assert!(matches!(blocks[1], IrContent::Image { .. }));
                assert!(matches!(blocks[2], IrContent::Unknown(_)));
            }
            other => panic!("expected structured blocks, got {other:?}"),
        }
    }

    #[test]
    fn string_and_blocks_tool_result_shapes_round_trip_distinctly() {
        let req = parse(rich_request_json());
        let back = round_trip_anthropic(&req);
        let json = to_json(&back);

        // Message 4 carried a plain string tool_result; it must still be a string.
        assert!(json["messages"][4]["content"][0]["content"].is_string());
        // Message 3 carried blocks; it must still be an array.
        assert!(json["messages"][3]["content"][0]["content"].is_array());
    }

    #[test]
    fn system_single_string_round_trips_as_string() {
        let req = parse(json!({
            "model": "m", "max_tokens": 8, "system": "one string",
            "messages": [{"role": "user", "content": "hi"}]
        }));
        let back = round_trip_anthropic(&req);
        assert!(to_json(&back)["system"].is_string());
    }

    #[test]
    fn non_standard_role_round_trips() {
        let ir_role = IrRole::from_wire("some-future-role");
        assert_eq!(ir_role.as_wire(), "some-future-role");
        assert_eq!(IrRole::from_wire("user").as_wire(), "user");
    }

    #[test]
    fn malformed_known_block_fails_loudly() {
        // A known type with a broken body must not degrade into an "unknown" block.
        let err = serde_json::from_value::<crate::models::anthropic::Message>(json!({
            "role": "user",
            "content": [{"type": "tool_use", "id": "t"}]
        }));
        assert!(err.is_err());
    }

    #[test]
    fn non_object_block_is_rejected() {
        let err = serde_json::from_value::<crate::models::anthropic::Message>(json!({
            "role": "user",
            "content": ["just a string"]
        }));
        assert!(err.is_err());
    }

    #[test]
    fn usage_round_trips_with_every_field() {
        let usage = crate::models::anthropic::Usage {
            input_tokens: 10,
            output_tokens: 20,
            cache_creation_input_tokens: Some(3),
            cache_read_input_tokens: Some(7),
            cache_creation: Some(crate::models::anthropic::CacheCreation {
                ephemeral_5m_input_tokens: Some(5),
                ephemeral_1h_input_tokens: None,
            }),
            server_tool_use: Some(crate::models::anthropic::ServerToolUse {
                web_search_requests: None,
                web_fetch_requests: Some(2),
            }),
            service_tier: Some("standard".to_string()),
            speed: None,
            inference_geo: Some("us".to_string()),
            iterations: Some(4),
        };

        let ir = IrUsage::from(&usage);
        let back = crate::models::anthropic::Usage::from(&ir);

        assert_eq!(serde_json::to_value(&back).unwrap(), serde_json::to_value(&usage).unwrap());
    }

    #[test]
    fn openai_usage_keeps_cached_tokens_out_of_input() {
        let usage = crate::models::openai::Usage {
            prompt_tokens: 100,
            completion_tokens: 40,
            total_tokens: 140,
            prompt_tokens_details: Some(crate::models::openai::PromptTokensDetails {
                cached_tokens: 30,
            }),
        };

        let ir = IrUsage::from_openai(&usage);
        assert_eq!(ir.input_tokens, 70, "cached tokens are not fresh input");
        assert_eq!(ir.output_tokens, 40);
        assert_eq!(ir.cache_read_input_tokens, Some(30));
        assert_eq!(ir.total_input(), 100, "fresh + cached reconstructs prompt_tokens");
    }

    #[test]
    fn loss_descriptions_are_value_free() {
        let loss = IrLoss::UnknownBlock { block_type: "server_tool_use".to_string() };
        assert!(loss.describe().contains("server_tool_use"));
        assert_eq!(
            IrLoss::ToolResultImage.describe(),
            "image inside tool_result cannot be represented (text-only tool message)"
        );
    }
}
