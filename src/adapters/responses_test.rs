#[cfg(test)]
mod tests {
    use crate::adapters::responses::{
        classify_event, classify_input_item, classify_output_item, request_from_ir,
        response_to_anthropic, stop_reason, usage_from_responses, EventDisposition,
        InputItemDisposition, OutputItemDisposition, ResponsesRequestOptions,
        ResponsesStreamTranslator,
    };
    use crate::adapters::AdapterLoss;
    use crate::ir::{IrRequest, IrUsage};
    use crate::models::anthropic::AnthropicRequest;
    use crate::reasoning::signature::SignatureMode;
    use serde_json::Value;

    fn fixture(name: &str) -> Value {
        let raw = match name {
            "responses_request.anthropic.json" => {
                include_str!("fixtures/responses_request.anthropic.json")
            }
            "responses_request.openai.golden.json" => {
                include_str!("fixtures/responses_request.openai.golden.json")
            }
            "responses_response.openai.json" => {
                include_str!("fixtures/responses_response.openai.json")
            }
            "responses_response.anthropic.golden.json" => {
                include_str!("fixtures/responses_response.anthropic.golden.json")
            }
            other => panic!("no JSON fixture named {other}"),
        };
        serde_json::from_str(raw).expect("fixture is valid JSON")
    }

    fn sse_fixture(name: &str) -> &'static str {
        match name {
            "responses_stream.openai.sse" => include_str!("fixtures/responses_stream.openai.sse"),
            "responses_stream.anthropic.golden.sse" => {
                include_str!("fixtures/responses_stream.anthropic.golden.sse")
            }
            other => panic!("no SSE fixture named {other}"),
        }
    }

    /// Parse an SSE document into ordered (event name, JSON data) pairs.
    fn parse_sse(text: &str) -> Vec<(String, Value)> {
        let mut events = Vec::new();
        for block in text.split("\n\n").filter(|b| !b.trim().is_empty()) {
            let mut name = None;
            let mut data = None;
            for line in block.lines() {
                if let Some(value) = line.strip_prefix("event: ") {
                    name = Some(value.trim().to_string());
                } else if let Some(value) = line.strip_prefix("data: ") {
                    data = Some(serde_json::from_str::<Value>(value).expect("valid JSON data"));
                }
            }
            events.push((name.expect("event line"), data.expect("data line")));
        }
        events
    }

    fn loss_labels(losses: &[AdapterLoss]) -> Vec<&'static str> {
        let mut labels: Vec<_> = losses.iter().map(AdapterLoss::label).collect();
        labels.sort_unstable();
        labels
    }

    #[test]
    fn request_fixture_matches_the_golden_body() {
        let anthropic_req: AnthropicRequest =
            serde_json::from_value(fixture("responses_request.anthropic.json"))
                .expect("fixture is a valid Anthropic request");
        let ir = IrRequest::from(&anthropic_req);
        let opts =
            ResponsesRequestOptions { model: "upstream/model".to_string(), ..Default::default() };

        let (body, losses) = request_from_ir(&ir, &opts);

        assert_eq!(body, fixture("responses_request.openai.golden.json"));
        assert_eq!(
            loss_labels(&losses),
            vec!["cache_control", "stop_sequences", "thinking_signature", "unsupported_block"],
            "the exact losses are part of the contract"
        );
    }

    #[test]
    fn response_fixture_matches_the_golden_anthropic_response() {
        let (response, losses) = response_to_anthropic(
            &fixture("responses_response.openai.json"),
            "claude-sonnet-4-6",
            SignatureMode::Omit,
        )
        .expect("fixture adapts");

        let actual = serde_json::to_value(&response).expect("response serializes");
        assert_eq!(actual, fixture("responses_response.anthropic.golden.json"));
        assert_eq!(
            loss_labels(&losses),
            vec!["server_tool_encrypted_content", "thinking_signature"]
        );
    }

    #[test]
    fn stream_fixture_matches_the_golden_anthropic_sse() {
        let mut translator =
            ResponsesStreamTranslator::new("claude-sonnet-4-6", SignatureMode::Omit);
        let mut translated = Vec::new();
        for (event, data) in parse_sse(sse_fixture("responses_stream.openai.sse")) {
            translated.extend(translator.translate(&event, &data));
        }
        translated.extend(translator.finish());

        let expected = parse_sse(sse_fixture("responses_stream.anthropic.golden.sse"));
        let actual: Vec<(String, Value)> = translated
            .iter()
            .map(|event| {
                (
                    event["type"].as_str().expect("every Anthropic event has a type").to_string(),
                    event.clone(),
                )
            })
            .collect();
        assert_eq!(actual, expected);
    }

    #[test]
    fn stream_without_terminal_event_is_closed_by_the_finalizer() {
        let mut translator =
            ResponsesStreamTranslator::new("claude-sonnet-4-6", SignatureMode::Omit);
        let events = translator.translate(
            "response.output_text.delta",
            &serde_json::json!({"type": "response.output_text.delta", "delta": "hi"}),
        );
        assert!(events.iter().any(|e| e["type"] == "message_start"));

        let tail = translator.finish();
        let types: Vec<&str> = tail.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(types, vec!["content_block_stop", "message_delta", "message_stop"]);
        assert!(translator.finish().is_empty(), "the finalizer is idempotent");
    }

    #[test]
    fn default_signature_mode_emits_a_provenance_signature_delta() {
        let mut translator =
            ResponsesStreamTranslator::new("claude-sonnet-4-6", SignatureMode::SelfProvenance);
        translator.translate(
            "response.output_item.added",
            &serde_json::json!({"item": {"type": "reasoning", "id": "rs_1"}}),
        );
        translator.translate(
            "response.reasoning_summary_text.delta",
            &serde_json::json!({"delta": "plan"}),
        );
        let out = translator.translate(
            "response.output_item.done",
            &serde_json::json!({"item": {"type": "reasoning", "id": "rs_1"}}),
        );
        let signature = out
            .iter()
            .find(|e| e["delta"]["type"] == "signature_delta")
            .expect("a completed thinking block gets a signature_delta");
        let sig = signature["delta"]["signature"].as_str().unwrap();
        assert!(
            crate::reasoning::signature::is_nexus_provenance(sig),
            "the signature must be self-describing provenance, never a forged Anthropic MAC"
        );
    }

    #[test]
    fn web_search_result_is_emitted_after_its_annotations() {
        let mut translator = ResponsesStreamTranslator::new("m", SignatureMode::Omit);
        translator.translate(
            "response.output_item.added",
            &serde_json::json!({"item": {"type": "web_search_call", "id": "ws_1",
                "action": {"type": "search", "query": "rust"}}}),
        );
        // The citation arrives after the call item: the result must still include it.
        translator.translate(
            "response.output_text.annotation.added",
            &serde_json::json!({"annotation": {"type": "url_citation", "url": "https://e.com",
                "title": "E"}}),
        );
        let out = translator.translate(
            "response.completed",
            &serde_json::json!({"response": {"id": "r", "status": "completed"}}),
        );

        let result = out
            .iter()
            .find(|e| e["content_block"]["type"] == "web_search_tool_result")
            .expect("server tool result emitted");
        assert_eq!(result["content_block"]["content"][0]["url"], "https://e.com");
        assert_eq!(result["content_block"]["content"][0]["title"], "E");
    }

    #[test]
    fn stream_failure_emits_an_anthropic_error_and_closes() {
        let mut translator =
            ResponsesStreamTranslator::new("claude-sonnet-4-6", SignatureMode::Omit);
        translator
            .translate("response.created", &serde_json::json!({"response": {"id": "resp_x"}}));
        let out = translator.translate(
            "response.failed",
            &serde_json::json!({"response": {"status": "failed", "error": {"message": "boom"}}}),
        );
        let types: Vec<&str> = out.iter().map(|e| e["type"].as_str().unwrap()).collect();
        assert_eq!(types, vec!["error", "message_stop"]);
        assert!(translator.finish().is_empty());
    }

    #[test]
    fn incomplete_max_output_tokens_maps_to_max_tokens() {
        assert_eq!(
            stop_reason(Some("incomplete"), Some("max_output_tokens"), false, false).as_deref(),
            Some("max_tokens")
        );
        assert_eq!(
            stop_reason(Some("incomplete"), Some("content_filter"), false, false).as_deref(),
            Some("refusal")
        );
        assert_eq!(stop_reason(Some("completed"), None, false, false).as_deref(), Some("end_turn"));
        assert_eq!(stop_reason(Some("completed"), None, true, false).as_deref(), Some("tool_use"));
        assert_eq!(stop_reason(Some("failed"), None, false, false), None);
    }

    #[test]
    fn usage_splits_cached_tokens_like_anthropic() {
        let usage = usage_from_responses(&serde_json::json!({
            "input_tokens": 120,
            "input_tokens_details": {"cached_tokens": 20},
            "output_tokens": 30
        }));
        assert_eq!(
            usage,
            IrUsage {
                input_tokens: 100,
                output_tokens: 30,
                cache_read_input_tokens: Some(20),
                cache_creation_input_tokens: Some(0),
                ..Default::default()
            }
        );
    }

    #[test]
    fn invalid_function_arguments_are_a_hard_error() {
        let body = serde_json::json!({
            "id": "resp_bad",
            "status": "completed",
            "output": [{
                "type": "function_call", "call_id": "c1", "name": "Bash",
                "arguments": "{not json"
            }]
        });
        let error = response_to_anthropic(&body, "m", SignatureMode::Omit)
            .expect_err("invalid arguments must not become {}");
        assert!(error.to_string().contains("Bash"));
    }

    #[test]
    fn missing_output_is_malformed() {
        let error =
            response_to_anthropic(&serde_json::json!({"id": "x"}), "m", SignatureMode::Omit)
                .expect_err("no output array");
        assert!(error.to_string().contains("output"));
    }

    #[test]
    fn reasoning_without_summary_becomes_redacted_thinking() {
        let body = serde_json::json!({
            "id": "resp_r",
            "status": "completed",
            "output": [{
                "type": "reasoning", "id": "rs_1", "summary": [],
                "encrypted_content": "opaque-blob"
            }]
        });
        let (response, _) = response_to_anthropic(&body, "m", SignatureMode::Omit).unwrap();
        let rendered = serde_json::to_value(&response).unwrap();
        assert_eq!(rendered["content"][0]["type"], "redacted_thinking");
        assert_eq!(rendered["content"][0]["data"], "opaque-blob");
    }

    #[test]
    fn vocabulary_classification_is_total() {
        assert_eq!(classify_input_item("message"), InputItemDisposition::Consumed);
        assert_eq!(classify_input_item("item_reference"), InputItemDisposition::ExplicitlyIgnored);
        assert_eq!(classify_input_item("web_search_call"), InputItemDisposition::Approximated);
        assert_eq!(classify_output_item("function_call"), OutputItemDisposition::Consumed);
        assert_eq!(classify_output_item("web_search_call"), OutputItemDisposition::Approximated);
        assert_eq!(classify_event("response.completed"), EventDisposition::Consumed);
        assert_eq!(classify_event("response.web_search_call.searching"), EventDisposition::Ignored);
        assert_eq!(classify_event("response.future_event"), EventDisposition::Unknown);
    }
}
