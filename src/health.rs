//! Startup model health-check (Issue #69, COR-18).
//!
//! Probes every configured upstream model with a minimal request at startup.
//! Results are logged at INFO level; failures WARN but never abort the process
//! the operator may intentionally run with a partial fleet.
//!
//! COR-18: each probe speaks the dialect of the upstream it targets (Anthropic
//! Messages vs OpenAI Chat Completions), probes run in parallel, and `main`
//! spawns them in the background AFTER the listeners are bound so a slow or
//! dead upstream can never delay accepting requests.

use crate::config::{Config, UpstreamType};
use reqwest::Client;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// Result of a single model health probe.
#[derive(Debug)]
pub struct ModelHealthResult {
    pub model_id: String,
    pub upstream_name: String,
    pub status: HealthStatus,
    pub latency_ms: u64,
}

/// Outcome of a health probe.
#[derive(Debug, PartialEq, Eq)]
pub enum HealthStatus {
    Healthy,
    Unhealthy(String),
    Timeout,
    Skipped(String),
}

/// One upstream:model pair to probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeTarget {
    pub upstream_name: String,
    pub target_model: String,
    pub display_id: String,
}

/// Dialect-specific probe request. Pure data so URL/header/body construction is
/// testable without touching the network.
#[derive(Debug, Clone, PartialEq)]
pub struct ProbeRequest {
    pub url: String,
    pub headers: Vec<(String, String)>,
    pub body: serde_json::Value,
}

impl ProbeRequest {
    /// Header value for `name` (case-insensitive), for tests and logging.
    #[cfg(test)]
    pub fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.as_str())
    }
}

/// Health-check probe timeout.
const PROBE_TIMEOUT: Duration = Duration::from_secs(5);

/// Plan the probes deterministically: one per unique (upstream, target model),
/// sorted by upstream then model so the log order is stable across the
/// unordered `model_map` HashMap. With no model mappings, the default upstream
/// is probed once.
pub fn plan_probes(config: &Config) -> Vec<ProbeTarget> {
    let mut by_pair: HashMap<(String, String), Vec<String>> = HashMap::new();
    for (claude_id, route) in &config.model_map {
        by_pair
            .entry((route.upstream_name.clone(), route.target_model.clone()))
            .or_default()
            .push(claude_id.clone());
    }

    let mut targets: Vec<ProbeTarget> = by_pair
        .into_iter()
        .map(|((upstream_name, target_model), mut claude_ids)| {
            claude_ids.sort();
            ProbeTarget {
                upstream_name,
                display_id: format!("{} -> {}", claude_ids[0], target_model),
                target_model,
            }
        })
        .collect();

    if targets.is_empty() {
        targets.push(ProbeTarget {
            upstream_name: "default".into(),
            target_model: "default".into(),
            display_id: "default upstream".into(),
        });
    }

    targets.sort_by(|a, b| {
        (&a.upstream_name, &a.target_model).cmp(&(&b.upstream_name, &b.target_model))
    });
    targets
}

/// Build the probe request for one target using that upstream's real dialect.
///
/// Anthropic Messages takes `x-api-key` + `anthropic-version` and a
/// `/v1/messages` body without `stream`; OpenAI-compatible upstreams (NIM,
/// OpenAI, OpenRouter) take a Bearer token and `/v1/chat/completions`.
pub fn build_probe_request(
    upstream_type: UpstreamType,
    base_url: &str,
    api_key: &str,
    target_model: &str,
) -> ProbeRequest {
    let base = base_url.trim_end_matches('/');
    match upstream_type {
        UpstreamType::Anthropic => ProbeRequest {
            url: format!("{base}/v1/messages"),
            headers: vec![
                ("x-api-key".to_string(), api_key.to_string()),
                ("anthropic-version".to_string(), "2023-06-01".to_string()),
                ("content-type".to_string(), "application/json".to_string()),
            ],
            body: serde_json::json!({
                "model": target_model,
                "max_tokens": 1,
                "messages": [{"role": "user", "content": "ping"}],
            }),
        },
        UpstreamType::NIM | UpstreamType::OpenAI | UpstreamType::OpenRouter => ProbeRequest {
            url: format!("{base}/v1/chat/completions"),
            headers: vec![
                ("authorization".to_string(), format!("Bearer {api_key}")),
                ("content-type".to_string(), "application/json".to_string()),
            ],
            body: serde_json::json!({
                "model": target_model,
                "messages": [{"role": "user", "content": "ping"}],
                "max_tokens": 1,
                "stream": false,
            }),
        },
    }
}

/// Run health checks against all configured model mappings in parallel.
///
/// Every probe is independent, so `join_all` overlaps their timeouts instead
/// of paying `PROBE_TIMEOUT` per model. Order of the results matches
/// [`plan_probes`]. Never panics or aborts.
pub async fn check_model_health(config: &Config, client: &Client) -> Vec<ModelHealthResult> {
    let probes = plan_probes(config).into_iter().map(|target| {
        let api_key = config.get_upstream_key(&target.upstream_name);
        let upstream_type = config.get_upstream_type(&target.upstream_name);
        let base_url = config
            .upstreams
            .get(&target.upstream_name)
            .or_else(|| config.upstreams.get("default"))
            .map(|u| u.base_url.clone())
            .unwrap_or_else(|| config.base_url.clone());
        let client = client.clone();

        async move {
            let Some(api_key) = api_key else {
                return ModelHealthResult {
                    model_id: target.display_id.clone(),
                    upstream_name: target.upstream_name.clone(),
                    status: HealthStatus::Skipped("no API key configured".into()),
                    latency_ms: 0,
                };
            };
            let request =
                build_probe_request(upstream_type, &base_url, &api_key, &target.target_model);
            probe_model(&client, request, &target).await
        }
    });

    futures::future::join_all(probes).await
}

/// Send one prepared probe and classify the outcome.
async fn probe_model(
    client: &Client,
    request: ProbeRequest,
    target: &ProbeTarget,
) -> ModelHealthResult {
    let start = Instant::now();

    let mut builder = client.post(&request.url).timeout(PROBE_TIMEOUT).json(&request.body);
    for (name, value) in &request.headers {
        builder = builder.header(name, value);
    }
    let resp = builder.send().await;

    let latency_ms = start.elapsed().as_millis() as u64;

    match resp {
        Ok(response) => ModelHealthResult {
            model_id: target.display_id.clone(),
            upstream_name: target.upstream_name.clone(),
            status: classify_probe_response(response.status().as_u16()),
            latency_ms,
        },
        Err(e) => {
            let status = if e.is_timeout() {
                HealthStatus::Timeout
            } else if e.is_connect() {
                HealthStatus::Unhealthy("connection refused".into())
            } else {
                HealthStatus::Unhealthy(format!("request failed: {e}"))
            };
            ModelHealthResult {
                model_id: target.display_id.clone(),
                upstream_name: target.upstream_name.clone(),
                status,
                latency_ms,
            }
        }
    }
}

/// Classify the HTTP status code from a probe response.
fn classify_probe_response(status: u16) -> HealthStatus {
    match status {
        200..=299 => HealthStatus::Healthy,
        429 => HealthStatus::Healthy, // rate limited = model exists and responds
        401 | 403 => HealthStatus::Unhealthy("authentication failed".into()),
        404 => HealthStatus::Unhealthy("model not found".into()),
        500..=599 => HealthStatus::Unhealthy(format!("server error: {status}")),
        _ => HealthStatus::Unhealthy(format!("unexpected status: {status}")),
    }
}

/// Log a summary table of health-check results.
pub fn log_health_summary(results: &[ModelHealthResult]) {
    if results.is_empty() {
        tracing::info!("[HEALTH] No models configured for health check");
        return;
    }

    let healthy = results.iter().filter(|r| r.status == HealthStatus::Healthy).count();
    let unhealthy = results
        .iter()
        .filter(|r| matches!(r.status, HealthStatus::Unhealthy(_) | HealthStatus::Timeout))
        .count();
    let skipped = results.iter().filter(|r| matches!(r.status, HealthStatus::Skipped(_))).count();

    tracing::info!(
        "[HEALTH] Startup health check: {} healthy, {} unhealthy, {} skipped ({} total)",
        healthy,
        unhealthy,
        skipped,
        results.len()
    );

    for result in results {
        match &result.status {
            HealthStatus::Healthy => {
                tracing::info!(
                    "[HEALTH]   UP   {} [{}] ({}ms)",
                    result.model_id,
                    result.upstream_name,
                    result.latency_ms
                );
            }
            HealthStatus::Unhealthy(reason) => {
                tracing::warn!(
                    "[HEALTH]   DOWN {} [{}] - {} ({}ms)",
                    result.model_id,
                    result.upstream_name,
                    reason,
                    result.latency_ms
                );
            }
            HealthStatus::Timeout => {
                tracing::warn!(
                    "[HEALTH]   DOWN {} [{}] - timeout ({}ms)",
                    result.model_id,
                    result.upstream_name,
                    result.latency_ms
                );
            }
            HealthStatus::Skipped(reason) => {
                tracing::info!(
                    "[HEALTH]   SKIP {} [{}] - {}",
                    result.model_id,
                    result.upstream_name,
                    reason
                );
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::ModelRoute;

    fn test_config() -> Config {
        let mut config = Config::minimal_for_tests();
        config.upstreams.insert(
            "default".into(),
            crate::config::UpstreamConfig {
                base_url: "http://default:8315".into(),
                api_key: Some("default-key".into()),
                upstream_type: None,
            },
        );
        config.upstreams.insert(
            "native".into(),
            crate::config::UpstreamConfig {
                base_url: "http://anthropic-upstream:9000/".into(),
                api_key: Some("anthropic-key".into()),
                upstream_type: Some(UpstreamType::Anthropic),
            },
        );
        config
    }

    fn route(upstream: &str, model: &str) -> ModelRoute {
        ModelRoute {
            upstream_name: upstream.into(),
            target_model: model.into(),
            thinking_mechanism: None,
        }
    }

    #[test]
    fn classify_200_is_healthy() {
        assert_eq!(classify_probe_response(200), HealthStatus::Healthy);
    }

    #[test]
    fn classify_429_is_healthy() {
        // Rate limited means the model exists and responds
        assert_eq!(classify_probe_response(429), HealthStatus::Healthy);
    }

    #[test]
    fn classify_401_is_auth_failure() {
        assert_eq!(
            classify_probe_response(401),
            HealthStatus::Unhealthy("authentication failed".into())
        );
    }

    #[test]
    fn classify_403_is_auth_failure() {
        assert_eq!(
            classify_probe_response(403),
            HealthStatus::Unhealthy("authentication failed".into())
        );
    }

    #[test]
    fn classify_404_is_not_found() {
        assert_eq!(classify_probe_response(404), HealthStatus::Unhealthy("model not found".into()));
    }

    #[test]
    fn classify_500_is_server_error() {
        assert_eq!(
            classify_probe_response(500),
            HealthStatus::Unhealthy("server error: 500".into())
        );
    }

    #[test]
    fn classify_502_is_server_error() {
        assert_eq!(
            classify_probe_response(502),
            HealthStatus::Unhealthy("server error: 502".into())
        );
    }

    #[test]
    fn classify_unexpected_status() {
        assert_eq!(
            classify_probe_response(418),
            HealthStatus::Unhealthy("unexpected status: 418".into())
        );
    }

    #[test]
    fn health_status_equality() {
        assert_eq!(HealthStatus::Healthy, HealthStatus::Healthy);
        assert_eq!(HealthStatus::Timeout, HealthStatus::Timeout);
        assert_ne!(HealthStatus::Healthy, HealthStatus::Timeout);
        assert_ne!(HealthStatus::Unhealthy("a".into()), HealthStatus::Unhealthy("b".into()));
    }

    // =========================================================================
    // COR-18: dialect-aware, deterministic probe planning
    // =========================================================================

    #[test]
    fn probe_anthropic_dialect_uses_messages_api() {
        let req = build_probe_request(
            UpstreamType::Anthropic,
            "http://anthropic:9000/",
            "sk-ant",
            "claude-opus",
        );
        assert_eq!(req.url, "http://anthropic:9000/v1/messages");
        assert_eq!(req.header("x-api-key"), Some("sk-ant"));
        assert_eq!(req.header("anthropic-version"), Some("2023-06-01"));
        assert_eq!(req.header("authorization"), None, "Anthropic uses x-api-key");
        assert_eq!(req.body["model"], "claude-opus");
        assert_eq!(req.body["max_tokens"], 1);
        assert!(req.body.get("stream").is_none(), "Messages API probe omits stream");
    }

    #[test]
    fn probe_openai_dialects_use_chat_completions() {
        for upstream_type in [UpstreamType::NIM, UpstreamType::OpenAI, UpstreamType::OpenRouter] {
            let req = build_probe_request(upstream_type, "http://up:1", "sk-x", "m");
            assert_eq!(req.url, "http://up:1/v1/chat/completions", "{upstream_type}");
            assert_eq!(
                req.header("authorization"),
                Some("Bearer sk-x"),
                "{upstream_type} must use Bearer auth"
            );
            assert_eq!(req.header("x-api-key"), None, "{upstream_type}");
            assert_eq!(req.body["stream"], false);
        }
    }

    #[test]
    fn plan_dedupes_pairs_and_is_sorted() {
        let mut config = test_config();
        // Insert in reverse order: the plan must still come out sorted.
        config.model_map.insert("claude-z".into(), route("native", "z-model"));
        config.model_map.insert("claude-b".into(), route("default", "b-model"));
        config.model_map.insert("claude-a".into(), route("default", "a-model"));
        // Same (upstream, model) pair as claude-b: deduplicated.
        config.model_map.insert("claude-b2".into(), route("default", "b-model"));

        let plan = plan_probes(&config);
        let pairs: Vec<_> =
            plan.iter().map(|t| (t.upstream_name.as_str(), t.target_model.as_str())).collect();
        assert_eq!(plan.len(), 3, "duplicate upstream:model pairs are probed once");
        assert_eq!(
            pairs,
            vec![("default", "a-model"), ("default", "b-model"), ("native", "z-model")]
        );
        // Deterministic display id: the smallest mapped Claude alias for the pair.
        assert_eq!(plan[1].display_id, "claude-b -> b-model");
    }

    #[test]
    fn plan_empty_model_map_probes_default() {
        let config = test_config();
        let plan = plan_probes(&config);
        assert_eq!(plan.len(), 1);
        assert_eq!(plan[0].upstream_name, "default");
        assert_eq!(plan[0].target_model, "default");
    }

    #[test]
    fn plan_keeps_upstream_association() {
        let mut config = test_config();
        config.model_map.insert("claude-a".into(), route("native", "claude-opus"));
        config.model_map.insert("claude-b".into(), route("default", "claude-opus"));
        let plan = plan_probes(&config);
        // Same model id on two providers stays two probes: capabilities are per provider.
        assert_eq!(plan.len(), 2);
        assert!(plan.iter().any(|t| t.upstream_name == "native"));
        assert!(plan.iter().any(|t| t.upstream_name == "default"));
    }

    #[test]
    fn log_summary_empty_does_not_panic() {
        // Just verifies no panic — the tracing output isn't captured here
        log_health_summary(&[]);
    }

    #[test]
    fn log_summary_mixed_results_does_not_panic() {
        let results = vec![
            ModelHealthResult {
                model_id: "m1".into(),
                upstream_name: "default".into(),
                status: HealthStatus::Healthy,
                latency_ms: 100,
            },
            ModelHealthResult {
                model_id: "m2".into(),
                upstream_name: "bigmodel".into(),
                status: HealthStatus::Unhealthy("auth failed".into()),
                latency_ms: 50,
            },
            ModelHealthResult {
                model_id: "m3".into(),
                upstream_name: "cf".into(),
                status: HealthStatus::Timeout,
                latency_ms: 5000,
            },
            ModelHealthResult {
                model_id: "m4".into(),
                upstream_name: "default".into(),
                status: HealthStatus::Skipped("no key".into()),
                latency_ms: 0,
            },
        ];
        log_health_summary(&results);
    }
}
