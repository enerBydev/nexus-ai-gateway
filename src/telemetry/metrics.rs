//! Extended Prometheus metrics for telemetry.
//!
//! Adds client_type labels to existing metrics infrastructure.

use crate::telemetry::fingerprint::ClientType;
use metrics::{counter, gauge, histogram};
use std::collections::HashSet;
use std::sync::{OnceLock, RwLock};

/// Upper bound on distinct model label values in this process. Unknown client-supplied
/// ids beyond this collapse into `other`, preventing unbounded Prometheus series.
const MAX_MODEL_LABELS: usize = 256;

struct ModelLabelAllowlist {
    max: usize,
    seen: RwLock<HashSet<String>>,
}

impl ModelLabelAllowlist {
    fn new(max: usize) -> Self {
        Self { max, seen: RwLock::new(HashSet::new()) }
    }

    fn resolve(&self, model: &str) -> String {
        let known = {
            let seen = self.seen.read().unwrap_or_else(|e| e.into_inner());
            seen.contains(model)
        };
        if known {
            return model.to_string();
        }
        let mut seen = self.seen.write().unwrap_or_else(|e| e.into_inner());
        if seen.len() < self.max {
            seen.insert(model.to_string());
            return model.to_string();
        }
        "other".to_string()
    }

    fn register(&self, model: &str) {
        let mut seen = self.seen.write().unwrap_or_else(|e| e.into_inner());
        if seen.len() < self.max {
            seen.insert(model.to_string());
        }
    }
}

fn model_labels() -> &'static ModelLabelAllowlist {
    static LABELS: OnceLock<ModelLabelAllowlist> = OnceLock::new();
    LABELS.get_or_init(|| ModelLabelAllowlist::new(MAX_MODEL_LABELS))
}

/// Register configured model ids before serving so unknown clients cannot crowd them out.
pub fn register_model_label(model: &str) {
    if !model.trim().is_empty() {
        model_labels().register(model);
    }
}

/// Bounded label for a model id. Never returns an unbounded client-controlled value.
pub fn model_label(model: &str) -> String {
    model_labels().resolve(model)
}

/// Record a request classified by client type.
/// Increments `nexus_requests_by_client_type` counter with the appropriate label.
pub fn record_client_type_request(client_type: ClientType) {
    counter!(
        "nexus_requests_by_client_type",
        "client_type" => client_type.to_string()
    )
    .increment(1);
}

/// Update the gauge for unique users seen today.
/// Called once per day after daily aggregation runs.
pub fn record_unique_users(count: u64) {
    gauge!("nexus_unique_users_today").set(count as f64);
}

/// Issue #75/#76: Record a request against the actual upstream model (as opposed to the
/// `nexus_requests_total` counter, which labels by the original Claude-alias model).
/// Increments `nexus_upstream_requests_total`.
pub fn record_upstream_request(upstream_model: &str, upstream_name: &str, streaming: bool) {
    counter!(
        "nexus_upstream_requests_total",
        "upstream_model" => model_label(upstream_model),
        "upstream_name" => upstream_name.to_string(),
        "streaming" => streaming.to_string(),
    )
    .increment(1);
}

/// Issue #76: Record upstream request duration (stream start to completion for streaming;
/// full handler duration for non-streaming). Records `nexus_upstream_duration_seconds`.
pub fn record_upstream_duration(upstream_model: &str, upstream_name: &str, duration_secs: f64) {
    histogram!(
        "nexus_upstream_duration_seconds",
        "upstream_model" => model_label(upstream_model),
        "upstream_name" => upstream_name.to_string(),
    )
    .record(duration_secs);
}

/// Issue #76: Record an upstream error with its classification reason (see
/// `ErrorClass::reason()`). Increments `nexus_upstream_errors_total`.
pub fn record_upstream_error(upstream_model: &str, upstream_name: &str, error_class: &str) {
    counter!(
        "nexus_upstream_errors_total",
        "upstream_model" => model_label(upstream_model),
        "upstream_name" => upstream_name.to_string(),
        "error_class" => error_class.to_string(),
    )
    .increment(1);
}

/// Issue #76: Record input/output token usage per upstream model. Increments
/// `nexus_upstream_tokens_total`, split by `direction` label. Zero-valued directions are
/// skipped so the series is only created when that direction actually occurred.
pub fn record_upstream_tokens(upstream_model: &str, input_tokens: u32, output_tokens: u32) {
    if input_tokens > 0 {
        counter!(
            "nexus_upstream_tokens_total",
            "upstream_model" => model_label(upstream_model),
            "direction" => "input",
        )
        .increment(input_tokens as u64);
    }
    if output_tokens > 0 {
        counter!(
            "nexus_upstream_tokens_total",
            "upstream_model" => model_label(upstream_model),
            "direction" => "output",
        )
        .increment(output_tokens as u64);
    }
}

/// COR-13: Record a first-byte (response headers) timeout. Increments
/// `nexus_first_byte_timeout_total` labelled by the upstream model/name and the
/// outcome of the bounded retry policy: `retry` (same model retried), `fallback`
/// (switched model) or `give_up` (budget exhausted, request fails).
pub fn record_first_byte_timeout(upstream_model: &str, upstream_name: &str, outcome: &str) {
    counter!(
        "nexus_first_byte_timeout_total",
        "upstream_model" => model_label(upstream_model),
        "upstream_name" => upstream_name.to_string(),
        "outcome" => outcome.to_string(),
    )
    .increment(1);
}

/// COR-24: expose the effective capability values per request. Gauges are labelled by
/// the bounded model label, the configured upstream name and a `kind` from a fixed set,
/// so the series stay bounded. `context_source` distinguishes an operator override, a
/// catalog guess, a probe and a fallback; `verified` is 1 only for live-confirmed data.
pub fn record_effective_capabilities(report: &crate::capabilities::CapabilityReport) {
    let model = model_label(&report.model);
    let upstream = report.upstream_name.clone();

    gauge!(
        "nexus_model_capabilities",
        "model" => model.clone(),
        "upstream" => upstream.clone(),
        "kind" => "context_limit",
        "source" => report.context_source.as_str(),
    )
    .set(report.context_limit as f64);

    gauge!(
        "nexus_model_capabilities",
        "model" => model.clone(),
        "upstream" => upstream.clone(),
        "kind" => "cc_context_window",
        "source" => "effective",
    )
    .set(report.cc_context_window as f64);

    gauge!(
        "nexus_model_capabilities",
        "model" => model.clone(),
        "upstream" => upstream.clone(),
        "kind" => "context_verified",
        "source" => report.context_source.as_str(),
    )
    .set(if report.context_is_verified() { 1.0 } else { 0.0 });

    if let Some(max_output) = report.max_output_tokens {
        gauge!(
            "nexus_model_capabilities",
            "model" => model.clone(),
            "upstream" => upstream.clone(),
            "kind" => "max_output_tokens",
            "source" => report.verification.as_str(),
        )
        .set(max_output as f64);
    }

    if let Some(pricing) = report.pricing {
        for (direction, value) in
            [("input", pricing.input_usd_per_mtok), ("output", pricing.output_usd_per_mtok)]
        {
            gauge!(
                "nexus_model_catalog_price_usd_per_mtok",
                "model" => model.clone(),
                "upstream" => upstream.clone(),
                "direction" => direction,
            )
            .set(value);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn model_labels_are_bounded() {
        let labels = ModelLabelAllowlist::new(2);
        assert_eq!(labels.resolve("a"), "a");
        assert_eq!(labels.resolve("b"), "b");
        assert_eq!(labels.resolve("c"), "other");
        assert_eq!(labels.resolve("a"), "a", "known labels stay exact");
    }

    #[test]
    fn client_type_display_values() {
        assert_eq!(ClientType::ClaudeCode.to_string(), "claude_code");
        assert_eq!(ClientType::AnthropicSDK.to_string(), "sdk");
        assert_eq!(ClientType::CustomScript.to_string(), "script");
        assert_eq!(ClientType::Unknown.to_string(), "unknown");
    }

    #[test]
    fn record_client_type_does_not_panic() {
        // Just verify it doesn't panic — metrics macros are safe to call
        record_client_type_request(ClientType::ClaudeCode);
        record_client_type_request(ClientType::Unknown);
    }

    #[test]
    fn record_unique_users_does_not_panic() {
        record_unique_users(42);
        record_unique_users(0);
    }

    #[test]
    fn record_effective_capabilities_does_not_panic() {
        let report = crate::capabilities::CapabilityReport::resolve(
            crate::config::UpstreamType::NIM,
            "default",
            "meta/llama-3-70b-instruct",
            200_000,
            180_000,
            crate::capabilities::ContextSource::Fallback,
        );
        record_effective_capabilities(&report);
    }

    #[test]
    fn test_record_upstream_request_does_not_panic() {
        record_upstream_request("meta/llama-3-70b-instruct", "default", true);
        record_upstream_request("meta/llama-3-70b-instruct", "default", false);
    }

    #[test]
    fn test_record_upstream_duration_does_not_panic() {
        record_upstream_duration("meta/llama-3-70b-instruct", "default", 1.234);
        record_upstream_duration("meta/llama-3-70b-instruct", "default", 0.0);
    }

    #[test]
    fn test_record_upstream_error_does_not_panic() {
        record_upstream_error("meta/llama-3-70b-instruct", "default", "429 rate limit (L2)");
    }

    #[test]
    fn test_record_upstream_tokens_does_not_panic() {
        record_upstream_tokens("meta/llama-3-70b-instruct", 100, 50);
    }

    #[test]
    fn test_record_upstream_tokens_skips_zero() {
        // Zero-valued directions must not panic and must not emit a series for that direction.
        record_upstream_tokens("meta/llama-3-70b-instruct", 0, 0);
    }

    #[test]
    fn test_record_first_byte_timeout_does_not_panic() {
        for outcome in ["retry", "fallback", "give_up"] {
            record_first_byte_timeout("meta/llama-3-70b-instruct", "default", outcome);
        }
    }
}
