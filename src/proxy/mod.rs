//! Proxy module - NEXUS AI Gateway request handling
//!
//! This module handles the core proxy logic, including:
//! - Error type definitions and parsing
//! - Rate limit detection
//! - Error classification (3-layer system)
//! - Model capability discovery
//! - Concurrency control (per-model semaphores)
//! - Retry logic with exponential backoff
//! - Streaming and non-streaming request handling

pub mod anthropic_passthrough;
pub mod classify;
pub mod concurrency;
pub mod discovery;
pub mod edit_metrics;
pub mod edit_rescue;
pub mod error_types;
pub mod headers;
pub mod non_streaming;
pub mod overflow_tracker;
pub mod rate_limit;
pub mod retry;
pub mod sse;
pub mod streaming;
pub mod token_scaling;

use axum::extract::ConnectInfo;
use axum::{http::HeaderMap, response::Response, Extension};
use metrics::{counter, gauge, histogram};
use reqwest::Client;

use std::sync::atomic::{AtomicU64, Ordering};

use crate::config::{Config, SharedConfig};
use crate::error::{ProxyError, ProxyResult};
use crate::models::anthropic;
use crate::tokenizer;
use crate::transform;

// Public re-exports for types used in main.rs
pub use concurrency::{CircuitBreaker, ModelSemaphores};
pub use discovery::{get_context_limit, ModelCache};

/// Global counter of active proxy connections.
/// Incremented on request entry, decremented on exit (via ConnectionGuard).
pub static ACTIVE_CONNECTIONS: AtomicU64 = AtomicU64::new(0);

/// RAII guard that decrements ACTIVE_CONNECTIONS on Drop.
/// Ensures the counter is always decremented, even on panic or early return.
struct ConnectionGuard;

impl ConnectionGuard {
    fn new() -> Self {
        ACTIVE_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
        let count = ACTIVE_CONNECTIONS.load(Ordering::Relaxed);
        tracing::debug!(" Connection opened (active: {})", count);
        gauge!("nexus_active_connections").set(count as f64);
        Self
    }
}

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
        let count = ACTIVE_CONNECTIONS.load(Ordering::Relaxed);
        tracing::debug!(" Connection closed (active: {})", count);
        gauge!("nexus_active_connections").set(count as f64);
    }
}

/// Validate semantic correctness of an Anthropic request before sending upstream.
/// Returns a ProxyError for invalid requests, preventing wasted API calls.
fn validate_request(req: &anthropic::AnthropicRequest) -> ProxyResult<()> {
    // Model must be non-empty
    if req.model.is_empty() {
        return Err(ProxyError::Transform("model field is required and cannot be empty".into()));
    }

    // Messages must be non-empty
    if req.messages.is_empty() {
        return Err(ProxyError::Transform(
            "messages array must contain at least one message".into(),
        ));
    }

    // max_tokens must be > 0
    if req.max_tokens == 0 {
        return Err(ProxyError::Transform("max_tokens must be greater than 0".into()));
    }

    // temperature must be in [0, 1] if specified
    if let Some(temp) = req.temperature {
        if !(0.0..=1.0).contains(&temp) {
            return Err(ProxyError::Transform(format!(
                "temperature must be between 0 and 1, got {}",
                temp
            )));
        }
    }

    // top_p must be in [0, 1] if specified
    if let Some(top_p) = req.top_p {
        if !(0.0..=1.0).contains(&top_p) {
            return Err(ProxyError::Transform(format!(
                "top_p must be between 0 and 1, got {}",
                top_p
            )));
        }
    }

    Ok(())
}

/// Full request dumps are opt-in: verbose logs alone must not expose prompts or metadata.
fn dump_enabled(raw: Option<&str>) -> bool {
    raw.map(|value| value == "1" || value.eq_ignore_ascii_case("true")).unwrap_or(false)
}

/// Remove identifiers that must never reach logs, even in an explicit dump.
fn redact_request_for_log(req: &mut anthropic::AnthropicRequest) {
    if let Some(metadata) = req.metadata.as_mut().and_then(|value| value.as_object_mut()) {
        for key in ["device_id", "user_id"] {
            if metadata.contains_key(key) {
                metadata
                    .insert(key.to_string(), serde_json::Value::String("<redacted>".to_string()));
            }
        }
    }
}

/// COR-14: metadata values are client identifiers. Replace the whole object before
/// logging the transformed request; only the presence of metadata is ever logged.
fn redact_metadata_for_log(metadata: &mut Option<serde_json::Value>) {
    if metadata.is_some() {
        *metadata = Some(serde_json::json!({"redacted": true}));
    }
}

/// Content-free description of a request for normal verbose logs.
fn request_log_summary(req: &anthropic::AnthropicRequest) -> String {
    let tools = req.tools.as_ref().map_or(0, Vec::len);
    let provider_tools = req.tools.as_ref().map_or(0, |tools| {
        tools
            .iter()
            .filter(|tool| tool.tool_type.as_deref().is_some_and(|kind| kind != "function"))
            .count()
    });
    format!(
        "model={} messages={} tools={} provider_tools={} stream={} max_tokens={}",
        req.model,
        req.messages.len(),
        tools,
        provider_tools,
        req.stream.unwrap_or(false),
        req.max_tokens
    )
}

/// Returns the context overflow threshold percentage (default: 90%).
/// Aligned with CC's effective window after overhead subtraction (P5).
/// Configurable via CC_OVERFLOW_THRESHOLD_PCT env var (range: 50-95).
pub(crate) fn get_overflow_threshold_pct() -> u32 {
    std::env::var("CC_OVERFLOW_THRESHOLD_PCT")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&pct| (50..=95).contains(&pct))
        .unwrap_or(90)
}

/// Issue #107/#119: minimum output budget that makes a request worth sending. When the
/// input leaves less than this inside the safe zone, the request is hopeless and is
/// rejected early instead of being sent to fail expensively (or return a degenerate
/// empty 200 that the non-streaming path can't decode).
pub(crate) const MIN_USEFUL_OUTPUT: u32 = 8192;

/// Outcome of the context pre-check.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum PreCheck {
    /// Request fits inside the safe zone as-is.
    Ok,
    /// Clamp `max_tokens` to this value (leaves headroom below the context limit).
    Clamp { safe_output: u32, safe_zone: u32 },
    /// Reject — input alone leaves less than `MIN_USEFUL_OUTPUT` inside the safe zone.
    Reject { safe_zone: u32 },
}

/// Decide how to handle a request given its estimated input, requested output, the
/// upstream context limit, and the overflow threshold percentage (Issue #107/#119).
///
/// The safe zone is `context_limit * pct%`. We clamp the output so `input + output` stays
/// inside it (leaving headroom — NIM returns a degenerate empty 200 when the total reaches
/// ~98%+ of the limit, verified empirically), and reject outright when the input is so
/// large that no useful output budget remains.
pub(crate) fn context_precheck(
    estimated_input: u32,
    requested_output: u32,
    context_limit: u32,
    threshold_pct: u32,
) -> PreCheck {
    let safe_zone = ((context_limit as u64 * threshold_pct as u64) / 100) as u32;
    if estimated_input.saturating_add(MIN_USEFUL_OUTPUT) > safe_zone {
        return PreCheck::Reject { safe_zone };
    }
    if estimated_input.saturating_add(requested_output) > safe_zone {
        // max_fit >= MIN_USEFUL_OUTPUT here (otherwise we'd have rejected above), so the
        // min/max chain never inverts and never panics like `clamp` would.
        let safe_output =
            safe_zone.saturating_sub(estimated_input).min(requested_output).max(MIN_USEFUL_OUTPUT);
        return PreCheck::Clamp { safe_output, safe_zone };
    }
    PreCheck::Ok
}

/// Resolve the raw CC context window without system overhead.
/// Priority order:
/// 1. CC_MODEL_CONTEXT_WINDOWS per-model mapping (highest priority)
/// 2. CLAUDE_CODE_AUTO_COMPACT_WINDOW (set by CC itself)
/// 3. CC_CONTEXT_WINDOW (manual override)
/// 4. Capability registry for the routed upstream model (COR-24): an unverified
///    catalog value may only tighten the 200K default, never widen it
/// 5. 200_000 fallback (default for standard Claude models)
pub(crate) fn resolve_raw_cc_context_window(model_id: &str, config: &Config) -> u32 {
    // 1. Per-model mapping (CC_MODEL_CONTEXT_WINDOWS env var)
    if let Some(&window) = config.cc_model_context_windows.get(model_id).filter(|&&w| w > 0) {
        tracing::debug!(
            "[CALIB] CC context window from per-model mapping: {} -> {}K",
            model_id,
            window / 1000
        );
        return window;
    }

    // 2. CLAUDE_CODE_AUTO_COMPACT_WINDOW (set by CC itself at runtime)
    if let Some(window) = std::env::var("CLAUDE_CODE_AUTO_COMPACT_WINDOW")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&w| w > 0)
    {
        tracing::debug!(
            "[CALIB] CC context window from CLAUDE_CODE_AUTO_COMPACT_WINDOW: {}K",
            window / 1000
        );
        return window;
    }

    // 3. CC_CONTEXT_WINDOW (manual override, current behavior)
    if let Some(window) =
        std::env::var("CC_CONTEXT_WINDOW").ok().and_then(|v| v.parse().ok()).filter(|&w| w > 0)
    {
        tracing::debug!("[CALIB] CC context window from CC_CONTEXT_WINDOW: {}K", window / 1000);
        return window;
    }

    // 4. COR-24: registry value for the upstream model this Claude alias routes to.
    // The cataloged number is the upstream's, not Claude's; while unverified it can
    // only lower the safe default.
    const SAFE_DEFAULT: u32 = 200_000;
    if let Some(route) = config.model_map.get(model_id) {
        let provider = config.get_upstream_type(&route.upstream_name);
        let caps =
            crate::capabilities::resolve_context(provider, &route.target_model, None, SAFE_DEFAULT);
        if caps.context_source == crate::capabilities::ContextSource::Catalog {
            let hint = caps.operational_context_window(SAFE_DEFAULT);
            tracing::debug!(
                "[CALIB] CC context window from capability registry: {} -> {}K (cataloged={}K, {})",
                route.target_model,
                hint / 1000,
                caps.context_window / 1000,
                caps.verification.as_str()
            );
            return hint;
        }
    }

    // 5. Default: 200K (standard for Claude Sonnet/Opus/Haiku)
    tracing::debug!("[CALIB] CC context window: default 200K");
    200_000
}

/// Resolve CC's effective context window, accounting for system overhead.
/// Matches Claude Code binary function Pd():
/// effective_window = raw_window - min(model_max_tokens, 20_000)
///
/// This ensures the proxy's overflow threshold aligns with CC's actual
/// auto-compact trigger (effective_window - 13_000).
///
/// COR-24: when the routed upstream model has a cataloged max output, that value
/// is reserved instead of Claude's max-tokens figure (never a Claude number for a
/// NIM backend).
pub(crate) fn resolve_cc_context_window(model_id: &str, config: &Config) -> u32 {
    let raw = resolve_raw_cc_context_window(model_id, config);
    let upstream_max_output = config.model_map.get(model_id).and_then(|route| {
        let provider = config.get_upstream_type(&route.upstream_name);
        crate::capabilities::lookup(provider, &route.target_model)
            .and_then(|caps| caps.max_output_tokens)
    });
    match upstream_max_output {
        Some(max_output) => {
            token_scaling::resolve_effective_cc_context_window_with(raw, model_id, Some(max_output))
        }
        None => token_scaling::resolve_effective_cc_context_window(raw, model_id),
    }
}

#[allow(clippy::too_many_arguments)] // Axum extractors + HeaderMap for Issue #35
pub async fn proxy_handler(
    Extension(shared_config): Extension<SharedConfig>,
    Extension(client): Extension<Client>,
    Extension(circuit_breaker): Extension<CircuitBreaker>,
    Extension(model_cache): Extension<ModelCache>,
    Extension(model_semaphores): Extension<ModelSemaphores>,
    Extension(calibration): Extension<tokenizer::CalibrationFactors>,
    Extension(telemetry_ctx): Extension<Option<crate::telemetry::TelemetryContext>>,
    headers: HeaderMap, // Issue #35 F4: Extract client headers for forwarding
    ConnectInfo(client_addr): ConnectInfo<std::net::SocketAddr>,
    // COR-07: the raw bytes are kept so the native Anthropic passthrough can forward the
    // client's original JSON instead of the typed (lossy for unknown intra-block fields)
    // request. The body limit still applies: Bytes buffers through the limited body.
    raw_body: Result<axum::body::Bytes, axum::extract::rejection::BytesRejection>,
) -> ProxyResult<Response> {
    // S3: Track active connections
    let _conn_guard = ConnectionGuard::new();

    // Invalid JSON, missing fields and oversized bodies become Anthropic-shaped errors
    // instead of Axum's plain-text 400/413/422.
    let raw_body = raw_body.map_err(crate::error::bytes_rejection_to_proxy_error)?;
    let mut req: anthropic::AnthropicRequest = serde_json::from_slice(&raw_body)
        .map_err(|e| ProxyError::Transform(format!("Invalid JSON request: {e}")))?;

    // Reject semantically invalid requests before metrics, transforms, or any upstream call.
    validate_request(&req)?;

    // Phase 4.5: Capture request metrics
    let start = std::time::Instant::now();
    let is_streaming = req.stream.unwrap_or(false);
    let model_name = crate::telemetry::metrics::model_label(&req.model);

    // Phase 4.5: Record request counter
    counter!(
        "nexus_requests_total",
        "model" => model_name.clone(),
        "streaming" => is_streaming.to_string()
    )
    .increment(1);

    // v0.18.0: Telemetry capture (if enabled)
    if let Some(ref telemetry) = telemetry_ctx {
        let fp = crate::telemetry::capture(&headers, &client_addr, &req, &telemetry.secret);
        crate::telemetry::metrics::record_client_type_request(fp.client_type);
        let store = telemetry.store.clone();
        tokio::spawn(async move {
            crate::telemetry::record_async(store, fp).await;
        });
    }

    // v0.11.0 (CR-04): Recover from poisoned RwLock instead of panicking
    // v4.1: ArcSwap provides lock-free reads, no poisoning possible
    let config = shared_config.load_full();

    // Issue #35 F4: Extract client headers for Anthropic header forwarding
    let client_headers = crate::proxy::headers::ClientHeaders::from_headers(&headers);
    if client_headers.anthropic_beta.is_some() {
        tracing::debug!(
            "📥 Client anthropic-beta: {}",
            client_headers.anthropic_beta.as_deref().unwrap_or("")
        );
    }
    if client_headers.anthropic_version.is_some() {
        tracing::debug!(
            "📥 Client anthropic-version: {}",
            client_headers.anthropic_version.as_deref().unwrap_or("")
        );
    }

    tracing::info!("Received request: model={} streaming={}", req.model, is_streaming);

    // v8.0: Log CC thinking/effort params for forensic investigation
    if let Some(thinking) = req.extra.get("thinking") {
        tracing::info!(
            "🧠 CC thinking config: {}",
            serde_json::to_string(thinking).unwrap_or_default()
        );
    }
    if let Some(effort) = req
        .extra
        .get("output_config")
        .and_then(|value| value.get("effort"))
        .and_then(|v| v.as_str())
    {
        tracing::info!("🎚️ CC requested effort: {}", effort);
    }
    // Log field names only: `extra` can carry client metadata and prompt-adjacent values.
    tracing::debug!(
        "📦 CC extra field names: {:?}",
        req.extra.as_object().map(|object| object.keys().collect::<Vec<_>>()).unwrap_or_default()
    );

    if config.verbose {
        if dump_enabled(std::env::var("NEXUS_DUMP_REQUESTS").ok().as_deref()) {
            let mut safe = req.clone();
            redact_request_for_log(&mut safe);
            tracing::trace!(
                "Incoming Anthropic request (explicit dump; prompts included): {}",
                serde_json::to_string_pretty(&safe).unwrap_or_default()
            );
        } else {
            tracing::debug!("Incoming request summary: {}", request_log_summary(&req));
        }
    }

    // Issue #35 F9: Pre-resolve upstream_name for conditional chat_template_kwargs
    let (target_model_pre, upstream_name_pre) =
        transform::resolve_model_and_upstream(&req.model, true, &config);

    // COR-07: an Anthropic upstream speaks the Messages API natively. Branch before the
    // OpenAI transform (and before the NIM-specific edit rescue) so the original body and
    // the native SSE events are relayed instead of being converted. Every other upstream
    // keeps the existing adapter path unchanged.
    if config.get_upstream_type(&upstream_name_pre) == crate::config::UpstreamType::Anthropic {
        tracing::info!(
            "🔌 Native Anthropic passthrough: upstream='{}' target='{}'",
            upstream_name_pre,
            target_model_pre
        );
        return anthropic_passthrough::handle_anthropic_passthrough(
            config,
            client,
            &raw_body,
            &req,
            &target_model_pre,
            &upstream_name_pre,
            model_semaphores,
            client_headers,
        )
        .await;
    }

    // Issue #88 P6 / #93: rescue Edit failures caused by CC Unicode normalization
    // before forwarding upstream — rewrites a unique fuzzy match on disk (guarded to
    // src/ within cwd) and turns the failing tool_result into success so the model
    // does not loop on an already-corrected file.
    if config.edit_rescue_enabled {
        crate::proxy::edit_rescue::rescue_request_edits(&mut req).await;
    }

    let transform_result =
        transform::anthropic_to_openai(req.clone(), &config, &upstream_name_pre)?;
    let mut openai_req = transform_result.request;
    let upstream_name = transform_result.upstream_name;

    // === Pre-check: Dynamic context limit clamping (Doc1) ===
    let resolved_context =
        get_context_limit(&model_cache, &client, &config, &openai_req.model, &upstream_name).await;
    let context_limit = resolved_context.limit;

    // Issue #28: Resolve CC context window dynamically
    let cc_context_window = resolve_cc_context_window(&req.model, &config);

    // COR-24: effective values + provenance for response headers and metrics. A
    // catalog guess is reported as such; it is never presented as a measured limit.
    let capability_report = crate::capabilities::CapabilityReport::resolve(
        config.get_upstream_type(&upstream_name),
        &upstream_name,
        &openai_req.model,
        context_limit,
        cc_context_window,
        resolved_context.source,
    );
    crate::telemetry::metrics::record_effective_capabilities(&capability_report);

    // v10.2: Use tiktoken (cl100k_base) for accurate pre-check instead of crude JSON.len()/4
    let estimated_input = tokenizer::estimate_from_openai_request(&openai_req);
    let requested_output = openai_req.max_tokens.unwrap_or(64000);

    // Issue #107/#119: leave headroom inside the context limit and reject hopeless
    // requests early (a near-full context makes NIM return a degenerate empty 200 that
    // the non-streaming path can't decode -> opaque 502).
    let threshold_pct = get_overflow_threshold_pct();
    match context_precheck(estimated_input, requested_output, context_limit, threshold_pct) {
        PreCheck::Reject { safe_zone } => {
            // Report the output budget actually left after the input, not the safe-zone total.
            let remaining_output = safe_zone.saturating_sub(estimated_input);
            tracing::warn!(
                "[WARN] Pre-check REJECT: ~{}tok input leaves {}tok < {}tok min output (safe zone {} = {}% of {}, model={}). Returning /compact error.",
                estimated_input, remaining_output, MIN_USEFUL_OUTPUT, safe_zone, threshold_pct, context_limit, openai_req.model
            );
            return Err(ProxyError::ContextOverflow(format!(
                "Context window nearly full: ~{} input tokens leave only {} tokens for output \
                 (fewer than the {} minimum; model limit {}, usable {}). Use /compact to reduce \
                 context, or switch to a larger-context model.",
                estimated_input, remaining_output, MIN_USEFUL_OUTPUT, context_limit, safe_zone
            )));
        }
        PreCheck::Clamp { safe_output, safe_zone } => {
            tracing::warn!(
                "[WARN] Pre-check: ~{}tok + {}tok > safe zone {} ({}% of {}, model={}). Clamping -> {} (headroom preserved)",
                estimated_input, requested_output, safe_zone, threshold_pct, context_limit, openai_req.model, safe_output
            );
            openai_req.max_tokens = Some(safe_output);
        }
        PreCheck::Ok => {}
    }

    if config.verbose {
        // COR-14: the transformed request may carry client metadata now; its values
        // must never reach a log line, even an explicit verbose dump.
        let mut loggable = openai_req.clone();
        redact_metadata_for_log(&mut loggable.metadata);
        tracing::trace!(
            "Transformed OpenAI request: {}",
            serde_json::to_string_pretty(&loggable).unwrap_or_default()
        );
    }

    let result = if is_streaming {
        let original_model = req.model.clone();
        streaming::handle_streaming(
            config,
            client,
            openai_req,
            &upstream_name,
            &original_model,
            model_semaphores,
            calibration,
            estimated_input, // v10.3: pass pre-computed estimate to avoid double tiktoken
            context_limit,   // v0.11.0 (CR-08): for input_tokens scaling
            cc_context_window, // Issue #28: resolved dynamically
            &circuit_breaker,
            crate::SHUTDOWN_TOKEN.clone(), // NEW: pass cancellation token for graceful shutdown
            client_headers.clone(), // Issue #35 F5: forward client headers for Anthropic upstreams
            capability_report.clone(), // COR-24: effective values for headers/metrics
        )
        .await
    } else {
        non_streaming::handle_non_streaming(
            config,
            client,
            openai_req,
            req,
            &upstream_name,
            model_semaphores,
            &circuit_breaker,
            context_limit,          // FIX 6: pass context_limit for token scaling
            cc_context_window,      // Issue #28: resolved dynamically
            client_headers.clone(), // Issue #35 F5: forward client headers for Anthropic upstreams
            capability_report,      // COR-24: effective values for headers/metrics
            calibration,            // COR-26: learn from authoritative upstream usage
            estimated_input,        // COR-26: the precheck estimate it corrects
        )
        .await
    };

    // Phase 4.5: Record request duration histogram
    histogram!(
        "nexus_request_duration_seconds",
        "model" => model_name
    )
    .record(start.elapsed().as_secs_f64());

    result
}

#[cfg(test)]
/// Crate-level mutex for synchronizing tests that modify process environment variables.
/// All env-mutating tests MUST acquire this lock to prevent cross-test interference.
static TEST_ENV_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
/// Crate-level mutex for synchronizing tests that share global atomics
/// (ACTIVE_CONNECTIONS, IS_DRAINING). Prevents cross-test interference
/// when tests run in parallel (default cargo test behavior).
static GLOBAL_STATE_TEST_MUTEX: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[cfg(test)]
/// RAII guard that clears specified env vars on creation and on drop.
/// Ensures test env vars never leak to other tests.
struct EnvGuard {
    keys: Vec<&'static str>,
}

#[cfg(test)]
impl EnvGuard {
    fn new(keys: Vec<&'static str>) -> Self {
        for k in &keys {
            std::env::remove_var(k);
        }
        Self { keys }
    }
}

#[cfg(test)]
impl Drop for EnvGuard {
    fn drop(&mut self) {
        for k in &self.keys {
            std::env::remove_var(k);
        }
    }
}

#[cfg(test)]
mod validation_tests {
    use super::*;
    use crate::models::anthropic;

    fn make_valid_request() -> anthropic::AnthropicRequest {
        anthropic::AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![anthropic::Message {
                role: "user".to_string(),
                content: anthropic::MessageContent::Text("Hello".to_string()),
                extra: serde_json::Value::Null,
            }],
            max_tokens: 1024,
            system: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: None,
            tools: None,
            metadata: None,
            extra: serde_json::Value::Null,
        }
    }

    #[test]
    fn test_valid_request_passes() {
        let req = make_valid_request();
        assert!(validate_request(&req).is_ok());
    }

    #[test]
    fn test_empty_model_rejected() {
        let mut req = make_valid_request();
        req.model = String::new();
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn test_empty_messages_rejected() {
        let mut req = make_valid_request();
        req.messages = vec![];
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn test_zero_max_tokens_rejected() {
        let mut req = make_valid_request();
        req.max_tokens = 0;
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn test_invalid_temperature_rejected() {
        let mut req = make_valid_request();
        req.temperature = Some(1.5);
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn test_negative_temperature_rejected() {
        let mut req = make_valid_request();
        req.temperature = Some(-0.5);
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn test_invalid_top_p_rejected() {
        let mut req = make_valid_request();
        req.top_p = Some(1.5);
        assert!(validate_request(&req).is_err());
    }

    #[test]
    fn test_boundary_temperature_accepted() {
        let mut req = make_valid_request();
        req.temperature = Some(0.0);
        assert!(validate_request(&req).is_ok());
        req.temperature = Some(1.0);
        assert!(validate_request(&req).is_ok());
    }

    fn handler_config() -> crate::config::Config {
        crate::config::Config {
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
            upstreams: Default::default(),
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
    async fn proxy_handler_rejects_invalid_request_before_upstream() {
        use axum::extract::connect_info::ConnectInfo;
        use axum::response::IntoResponse;
        use axum::Extension;
        use std::net::SocketAddr;

        let shared_config: crate::config::SharedConfig =
            std::sync::Arc::new(arc_swap::ArcSwap::from_pointee(handler_config()));
        let mut req = make_valid_request();
        req.messages = vec![];

        let error = proxy_handler(
            Extension(shared_config),
            Extension(reqwest::Client::new()),
            Extension(std::sync::Arc::new(crate::proxy::concurrency::CircuitBreakerMap::new(
                false, 10, 60,
            ))),
            Extension(std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashMap::new(),
            ))),
            Extension(std::sync::Arc::new(tokio::sync::RwLock::new(
                std::collections::HashMap::new(),
            ))),
            Extension(crate::tokenizer::CalibrationFactors::new()),
            Extension(None::<crate::telemetry::TelemetryContext>),
            axum::http::HeaderMap::new(),
            ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 40000))),
            Ok(axum::body::Bytes::from(serde_json::to_vec(&req).expect("request serializes"))),
        )
        .await
        .expect_err("invalid request must not reach an upstream");

        assert!(matches!(error, ProxyError::Transform(_)), "unexpected error: {error:?}");
        let response = error.into_response();
        assert_eq!(response.status(), axum::http::StatusCode::BAD_REQUEST);
    }
}

#[cfg(test)]
mod json_rejection_tests {
    use super::*;
    use axum::body::Body;
    use axum::extract::rejection::JsonRejection;
    use axum::extract::DefaultBodyLimit;
    use axum::http::{header::CONTENT_TYPE, Request, StatusCode};
    use axum::routing::post;
    use axum::{Json, Router};
    use tower::ServiceExt;

    async fn echo(
        json_req: Result<Json<anthropic::AnthropicRequest>, JsonRejection>,
    ) -> Result<Json<serde_json::Value>, crate::error::ProxyError> {
        let Json(req) = json_req.map_err(crate::error::json_rejection_to_proxy_error)?;
        Ok(Json(serde_json::json!({"model": req.model})))
    }

    fn app(limit: usize) -> Router {
        Router::new().route("/v1/messages", post(echo)).layer(DefaultBodyLimit::max(limit))
    }

    async fn post_json(app: Router, body: &str) -> (StatusCode, serde_json::Value) {
        let response = app
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/messages")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .expect("request"),
            )
            .await
            .expect("router response");
        let status = response.status();
        let bytes =
            axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("response body");
        (status, serde_json::from_slice(&bytes).expect("rejection must be Anthropic JSON"))
    }

    #[tokio::test]
    async fn malformed_json_is_anthropic_400() {
        let (status, body) = post_json(app(1024), "{not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }

    #[tokio::test]
    async fn missing_required_field_is_anthropic_400() {
        let (status, body) = post_json(app(1024), r#"{"model":"m"}"#).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }

    #[tokio::test]
    async fn oversized_body_is_anthropic_413() {
        let body = format!(
            r#"{{"model":"m","messages":[{{"role":"user","content":"{}"}}],"max_tokens":10}}"#,
            "x".repeat(256)
        );
        let (status, parsed) = post_json(app(64), &body).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(parsed["type"], "error");
        assert_eq!(parsed["error"]["type"], "request_too_large");
    }

    #[tokio::test]
    async fn valid_body_reaches_handler() {
        let (status, body) = post_json(
            app(1024),
            r#"{"model":"m","messages":[{"role":"user","content":"hi"}],"max_tokens":10}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["model"], "m");
    }
}

#[cfg(test)]
mod log_redaction_tests {
    use super::*;

    fn request() -> anthropic::AnthropicRequest {
        anthropic::AnthropicRequest {
            model: "claude-sonnet-4-6".to_string(),
            messages: vec![anthropic::Message {
                role: "user".to_string(),
                content: anthropic::MessageContent::Text("TOP_SECRET_PROMPT".to_string()),
                extra: serde_json::Value::Null,
            }],
            max_tokens: 64,
            system: None,
            temperature: None,
            top_p: None,
            top_k: None,
            stop_sequences: None,
            stream: Some(true),
            tools: None,
            metadata: Some(serde_json::json!({
                "device_id": "device-123",
                "user_id": "user-123",
                "trace": "keep"
            })),
            extra: serde_json::json!({}),
        }
    }

    #[test]
    fn dumps_are_opt_in() {
        for raw in [None, Some("0"), Some("false"), Some("no")] {
            assert!(!dump_enabled(raw), "{raw:?}");
        }
        for raw in [Some("1"), Some("true"), Some("TRUE")] {
            assert!(dump_enabled(raw), "{raw:?}");
        }
    }

    #[test]
    fn metadata_identifiers_are_redacted() {
        let mut req = request();
        redact_request_for_log(&mut req);
        let metadata = req.metadata.expect("metadata");
        assert_eq!(metadata["device_id"], "<redacted>");
        assert_eq!(metadata["user_id"], "<redacted>");
        assert_eq!(metadata["trace"], "keep");
    }

    #[test]
    fn summary_contains_no_prompt_text() {
        let summary = request_log_summary(&request());
        assert!(!summary.contains("TOP_SECRET_PROMPT"));
        assert!(summary.contains("messages=1"));
        assert!(summary.contains("stream=true"));
    }

    #[test]
    fn transformed_metadata_is_redacted_before_logging() {
        let mut metadata = Some(serde_json::json!({"user_id": "user-secret-123"}));
        redact_metadata_for_log(&mut metadata);
        let rendered = serde_json::to_string(&metadata).expect("serialize");
        assert!(!rendered.contains("user-secret-123"), "metadata values must never be logged");
        assert!(rendered.contains("redacted"));

        // Absent metadata stays absent (no empty object injected into the dump).
        let mut none = None;
        redact_metadata_for_log(&mut none);
        assert!(none.is_none());
    }
}

#[cfg(test)]
mod threshold_tests {
    use super::*;

    #[test]
    fn test_default_threshold_is_90() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CC_OVERFLOW_THRESHOLD_PCT"]);
        assert_eq!(get_overflow_threshold_pct(), 90);
    }

    #[test]
    fn test_custom_threshold_valid() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CC_OVERFLOW_THRESHOLD_PCT"]);
        std::env::set_var("CC_OVERFLOW_THRESHOLD_PCT", "75");
        assert_eq!(get_overflow_threshold_pct(), 75);
    }

    #[test]
    fn test_threshold_below_minimum_rejected() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CC_OVERFLOW_THRESHOLD_PCT"]);
        std::env::set_var("CC_OVERFLOW_THRESHOLD_PCT", "40");
        assert_eq!(get_overflow_threshold_pct(), 90);
    }

    #[test]
    fn test_threshold_above_maximum_rejected() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CC_OVERFLOW_THRESHOLD_PCT"]);
        std::env::set_var("CC_OVERFLOW_THRESHOLD_PCT", "99");
        assert_eq!(get_overflow_threshold_pct(), 90);
    }
}

#[cfg(test)]
mod context_window_tests {
    use super::*;

    fn make_minimal_config() -> Config {
        Config {
            port: 8315,
            bind_addr: "127.0.0.1".to_string(),
            admin_bind_addr: "127.0.0.1".to_string(),
            admin_port: 8316,
            admin_auth_token: None,
            client_auth_token: None,
            base_url: "https://test.example.com".to_string(),
            api_key: Some("test-key".to_string()),
            reasoning_model: None,
            completion_model: None,
            debug: false,
            verbose: false,
            web_fetch_enabled: true,
            web_fetch_max_retries: 3,
            web_fetch_timeout_secs: 15,
            upstreams: Default::default(),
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
            disable_health_check: false,
            disable_thinking_models: Vec::new(),
            thinking_budget_tokens: None,
            max_request_body_bytes: 32 * 1024 * 1024,
            cors_allowed_origins: Vec::new(),
            edit_rescue_enabled: false,
        }
    }

    #[test]
    fn test_default_fallback_200k() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        let config = make_minimal_config();
        assert_eq!(resolve_cc_context_window("claude-sonnet-4-6", &config), 180_000);
    }

    #[test]
    fn test_cc_context_window_override() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        std::env::set_var("CC_CONTEXT_WINDOW", "150000");
        let config = make_minimal_config();
        assert_eq!(resolve_cc_context_window("claude-sonnet-4-6", &config), 130_000);
    }

    #[test]
    fn test_claude_auto_compact_takes_priority() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        std::env::set_var("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "100000");
        std::env::set_var("CC_CONTEXT_WINDOW", "150000");
        let config = make_minimal_config();
        // CLAUDE_CODE_AUTO_COMPACT_WINDOW should take priority over CC_CONTEXT_WINDOW
        assert_eq!(resolve_cc_context_window("claude-sonnet-4-6", &config), 80_000);
    }

    #[test]
    fn test_per_model_mapping_highest_priority() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        std::env::set_var("CLAUDE_CODE_AUTO_COMPACT_WINDOW", "100000");
        std::env::set_var("CC_CONTEXT_WINDOW", "150000");
        let mut config = make_minimal_config();
        config.cc_model_context_windows.insert("claude-opus-4-6".to_string(), 1_000_000);
        // Per-model mapping should take priority over both env vars
        assert_eq!(resolve_cc_context_window("claude-opus-4-6", &config), 980_000);
        // Unmapped model should fall through to CLAUDE_CODE_AUTO_COMPACT_WINDOW
        assert_eq!(resolve_cc_context_window("claude-sonnet-4-6", &config), 80_000);
    }

    #[test]
    fn test_effective_window_subtracts_overhead() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        let config = make_minimal_config();
        assert_eq!(resolve_cc_context_window("claude-sonnet-4-6", &config), 180_000);
    }

    #[test]
    fn test_effective_window_opus_4_6() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        let config = make_minimal_config();
        assert_eq!(resolve_cc_context_window("claude-opus-4-6", &config), 180_000);
    }

    #[test]
    fn test_effective_window_old_model() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        let config = make_minimal_config();
        // claude-3-sonnet: max_tokens=8192, reserved=min(8192,20000)=8192
        assert_eq!(resolve_cc_context_window("claude-3-sonnet", &config), 200_000 - 8_192);
    }

    // =========================================================================
    // COR-24: capability registry integration
    // =========================================================================

    fn route_to(upstream: &str, target: &str) -> crate::config::ModelRoute {
        crate::config::ModelRoute {
            upstream_name: upstream.to_string(),
            target_model: target.to_string(),
            thinking_mechanism: None,
        }
    }

    #[test]
    fn test_unverified_catalog_does_not_widen_cc_window() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        let mut config = make_minimal_config();
        config.model_map.insert(
            "claude-opus-4-6".to_string(),
            route_to("default", "nvidia/nemotron-3-ultra-550b-a55b"),
        );
        // The registry catalogs 1M for this NIM model, but unverified values may only
        // tighten: CC keeps the 200K default instead of trusting a guess.
        assert_eq!(resolve_raw_cc_context_window("claude-opus-4-6", &config), 200_000);
        // Max output comes from the upstream catalog (65,536 -> capped at 20K overhead).
        assert_eq!(resolve_cc_context_window("claude-opus-4-6", &config), 180_000);
    }

    #[test]
    fn test_cc_model_context_windows_wins_over_catalog() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["CLAUDE_CODE_AUTO_COMPACT_WINDOW", "CC_CONTEXT_WINDOW"]);
        let mut config = make_minimal_config();
        config.model_map.insert(
            "claude-opus-4-6".to_string(),
            route_to("default", "nvidia/nemotron-3-ultra-550b-a55b"),
        );
        config.cc_model_context_windows.insert("claude-opus-4-6".to_string(), 500_000);
        assert_eq!(resolve_raw_cc_context_window("claude-opus-4-6", &config), 500_000);
    }
}

#[cfg(test)]
mod connection_counter_tests {
    use super::*;

    #[test]
    fn test_active_connections_increment_decrement() {
        let _guard = GLOBAL_STATE_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        ACTIVE_CONNECTIONS.store(0, Ordering::Relaxed);
        assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 0);

        ACTIVE_CONNECTIONS.fetch_add(1, Ordering::Relaxed);
        assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 1);

        ACTIVE_CONNECTIONS.fetch_sub(1, Ordering::Relaxed);
        assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_connection_guard_raii() {
        let _guard = GLOBAL_STATE_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        ACTIVE_CONNECTIONS.store(0, Ordering::Relaxed);

        {
            let _guard = ConnectionGuard::new();
            assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 1);

            let _guard2 = ConnectionGuard::new();
            assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 2);
        }

        assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn test_connection_guard_manual_drop() {
        let _guard = GLOBAL_STATE_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        ACTIVE_CONNECTIONS.store(0, Ordering::Relaxed);

        let guard = ConnectionGuard::new();
        assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 1);

        // Explicitly drop the guard
        drop(guard);
        assert_eq!(ACTIVE_CONNECTIONS.load(Ordering::Relaxed), 0);
    }
}

// Phase 5: Graceful shutdown tests for S1-S11
#[cfg(test)]
mod drain_state_tests {
    use super::GLOBAL_STATE_TEST_MUTEX;
    use crate::IS_DRAINING;
    use std::sync::atomic::Ordering;

    #[test]
    fn test_is_draining_default_false() {
        let _guard = GLOBAL_STATE_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        // Reset to known state
        IS_DRAINING.store(false, Ordering::Relaxed);
        assert!(!IS_DRAINING.load(Ordering::Relaxed));
    }

    #[test]
    fn test_is_draining_set_true() {
        let _guard = GLOBAL_STATE_TEST_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        IS_DRAINING.store(true, Ordering::Relaxed);
        assert!(IS_DRAINING.load(Ordering::Relaxed));
        // Reset
        IS_DRAINING.store(false, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod shutdown_token_tests {
    use tokio_util::sync::CancellationToken;

    #[tokio::test]
    async fn test_cancellation_token_cancelled() {
        let token = CancellationToken::new();
        assert!(!token.is_cancelled());
        token.cancel();
        assert!(token.is_cancelled());
    }

    #[tokio::test]
    async fn test_cancellation_token_clone_cancelled() {
        let token = CancellationToken::new();
        let clone = token.clone();
        token.cancel();
        assert!(clone.is_cancelled());
    }

    #[tokio::test]
    async fn test_cancellation_token_select() {
        let token = CancellationToken::new();
        let token_clone = token.clone();
        // Cancel after a short delay
        tokio::spawn(async move {
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            token_clone.cancel();
        });
        // Should resolve when cancelled
        tokio::select! {
            _ = token.cancelled() => {
                // Success — token was cancelled
            }
            _ = tokio::time::sleep(std::time::Duration::from_secs(1)) => {
                panic!("Token should have been cancelled");
            }
        }
    }
}

#[cfg(test)]
mod semaphore_permit_lifetime_tests {
    use std::sync::Arc;
    use std::time::Duration;

    #[tokio::test]
    async fn permit_is_held_for_the_whole_stream() {
        // COR-20: a stream keeps its per-model permit until it ends. Releasing it
        // early (as soon as tokens flowed) let more than `max_concurrent` streams run
        // at once. While the "stream" holds it, a second request must wait.
        let semaphore = Arc::new(tokio::sync::Semaphore::new(1));
        let permit = semaphore.clone().acquire_owned().await.unwrap();

        assert!(
            tokio::time::timeout(Duration::from_millis(20), semaphore.clone().acquire_owned())
                .await
                .is_err(),
            "a second stream must wait while the first holds the permit"
        );

        drop(permit);
        assert!(
            semaphore.try_acquire().is_ok(),
            "the permit is released only when the stream ends"
        );
    }
}

#[cfg(test)]
mod drain_timeout_tests {
    use super::*;

    fn get_drain_timeout_secs() -> u64 {
        std::env::var("DRAIN_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(30)
    }

    #[test]
    fn test_drain_timeout_default() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["DRAIN_TIMEOUT_SECS"]);
        // Default should be 30
        assert_eq!(get_drain_timeout_secs(), 30);
    }

    #[test]
    fn test_drain_timeout_custom() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["DRAIN_TIMEOUT_SECS"]);
        std::env::set_var("DRAIN_TIMEOUT_SECS", "60");
        assert_eq!(get_drain_timeout_secs(), 60);
    }

    #[test]
    fn test_drain_timeout_invalid_uses_default() {
        let _guard = TEST_ENV_MUTEX.lock().unwrap_or_else(|e| e.into_inner());
        let _env = EnvGuard::new(vec!["DRAIN_TIMEOUT_SECS"]);
        std::env::set_var("DRAIN_TIMEOUT_SECS", "invalid");
        // Invalid value should fall back to default
        assert_eq!(get_drain_timeout_secs(), 30);
    }
}

#[cfg(test)]
mod service_file_tests {
    #[test]
    fn test_service_file_has_killmode_process() {
        let service_content = include_str!("../../scripts/nexus-ai-gateway.service");
        assert!(
            service_content.contains("KillMode=process"),
            "Service file must have KillMode=process"
        );
        assert!(
            service_content.contains("TimeoutStopSec=45"),
            "Service file must have TimeoutStopSec=45"
        );
        assert!(
            service_content.contains("SendSIGKILL=no"),
            "Service file must have SendSIGKILL=no"
        );
        assert!(
            !service_content.contains("ExecStartPre"),
            "Service file must NOT have ExecStartPre (can't be set when KillMode is process)"
        );
        assert!(
            !service_content.contains("StandardOutput=append:"),
            "logs must go through journald, not a file opened by systemd"
        );
        assert!(!service_content.contains("/tmp/nexus-ai-gateway.log"));
        assert!(service_content.contains("StateDirectory=nexus-ai-gateway"));
        assert!(service_content.contains("PrivateTmp=true"));
        assert!(service_content.contains(
            "ReadWritePaths=%h/.local/state/nexus-ai-gateway %h/.local/share/nexus-ai-gateway"
        ));
    }
}

#[cfg(test)]
mod ops_scripts_tests {
    /// The post-merge hook runs on every `git pull` that lands on main -- including the
    /// ones the git-sync daemon does every 60s. It used to rebuild, install and restart
    /// the service from there, so a routine pull was an implicit deploy. Keep a future
    /// edit from quietly reintroducing that.
    #[test]
    fn post_merge_hook_never_deploys() {
        let hook = include_str!("../../scripts/hooks/post-merge");
        for forbidden in [
            "cargo build",
            "cargo install",
            "install -m",
            "systemctl --user restart",
            "systemctl --user start",
        ] {
            assert!(
                !hook.contains(forbidden),
                "post-merge must not deploy, but contains {forbidden:?}"
            );
        }
        assert!(
            hook.contains("task service-install"),
            "post-merge should point at the explicit deploy command"
        );
    }

    /// pre-push validates; it must not be a second implicit deployment layer.
    #[test]
    fn pre_push_hook_validates_only() {
        let hook = include_str!("../../scripts/hooks/pre-push");
        for forbidden in
            ["Auto-deploy", "cargo build --release", "install -m 0755", "systemctl --user restart"]
        {
            assert!(
                !hook.contains(forbidden),
                "pre-push must not deploy, but contains {forbidden:?}"
            );
        }
        assert!(hook.contains("cargo test"));
        assert!(hook.contains("cargo clippy"));
    }

    /// A workstation can redirect Cargo's target dir (CARGO_TARGET_DIR or
    /// .cargo/config.toml), so the Taskfile must ask cargo instead of hardcoding
    /// target/release. An absolute BUILD_DIR also means the old `./{{.BUILD_DIR}}`
    /// prefix would have been wrong.
    #[test]
    fn taskfile_resolves_target_dir_from_cargo() {
        let taskfile = include_str!("../../Taskfile.yaml");
        assert!(taskfile.contains("cargo-target-dir.sh"));
        assert!(!taskfile.contains("BUILD_DIR: target/release"));
        assert!(!taskfile.contains("./{{.BUILD_DIR}}"));
        assert!(taskfile.contains("cargo build --release --locked"));
    }
}

#[cfg(test)]
mod keepalive_interval_tests {
    use crate::proxy::streaming::KEEPALIVE_INTERVAL_SECS;

    #[test]
    fn test_keepalive_interval_is_30s() {
        // Verify the constant is accessible and correct
        assert_eq!(KEEPALIVE_INTERVAL_SECS, 30);
    }
}

#[cfg(test)]
mod precheck_tests {
    use super::{context_precheck, PreCheck, MIN_USEFUL_OUTPUT};

    // glm-5.1 limit; safe_zone @90% = 182476.
    const LIMIT: u32 = 202752;

    #[test]
    fn rejects_when_input_leaves_no_useful_output() {
        // 190000 + 8192 > 182476 -> hopeless (Issue #107).
        assert_eq!(
            context_precheck(190_000, 64_000, LIMIT, 90),
            PreCheck::Reject { safe_zone: 182_476 }
        );
    }

    #[test]
    fn clamps_with_headroom_for_panthera_case() {
        // The exact failing case: 149379 input + 64000 requested. Clamp to the safe zone,
        // leaving ~10% headroom (was filling to 99.9% -> degenerate empty 200).
        assert_eq!(
            context_precheck(149_379, 64_000, LIMIT, 90),
            PreCheck::Clamp { safe_output: 33_097, safe_zone: 182_476 }
        );
    }

    #[test]
    fn clamp_caps_at_max_fit_not_requested() {
        // input 150000 + requested 40000 = 190000 > safe_zone -> clamp to 32476 (max fit).
        assert_eq!(
            context_precheck(150_000, 40_000, LIMIT, 90),
            PreCheck::Clamp { safe_output: 32_476, safe_zone: 182_476 }
        );
    }

    #[test]
    fn ok_when_request_fits_inside_safe_zone() {
        assert_eq!(context_precheck(10_000, 4_000, LIMIT, 90), PreCheck::Ok);
    }

    #[test]
    fn small_requested_below_min_useful_does_not_panic_and_is_ok() {
        // requested (4000) < MIN_USEFUL_OUTPUT but the total fits -> Ok, no clamp/panic.
        assert!(4_000 < MIN_USEFUL_OUTPUT);
        assert_eq!(context_precheck(170_000, 4_000, LIMIT, 90), PreCheck::Ok);
    }

    #[test]
    fn degenerate_empty_200_body_decodes_with_optional_usage() {
        // Issue #119: NIM's near-full-context degenerate 200. Must decode (usage Option)
        // so the empty-choices guard can turn it into a clear ContextOverflow error.
        let body = r#"{"id":"","choices":[],"created":0,"model":"","service_tier":null,"system_fingerprint":null,"object":"chat.completion","usage":null}"#;
        let resp: crate::models::openai::OpenAIResponse =
            serde_json::from_str(body).expect("degenerate body must decode with Option usage");
        assert!(resp.choices.is_empty(), "guard relies on empty choices");
        assert!(resp.usage.is_none(), "usage:null must decode to None");
    }
}
