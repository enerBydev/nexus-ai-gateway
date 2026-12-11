use std::time::Duration;

use reqwest::Client;

use crate::config::{Config, UpstreamType};
use crate::error::{ProxyError, ProxyResult};
use crate::models::openai;
use crate::proxy::classify::{
    classify_error, delay_with_jitter, error_regexes, extract_safe_max_tokens_from_error,
    ErrorClass, MAX_RETRIES, MIN_CLAMP_TOKENS,
};
use crate::proxy::error_types::parse_upstream_error;
use crate::proxy::overflow_tracker::OverflowLoopTracker;

// v0.11.0: Stream stability constants (CR-01, CR-02)
// CR3-fix: Configurable via CHUNK_TIMEOUT_SECS env var (default 120s)
pub(crate) fn chunk_timeout_secs() -> u64 {
    std::env::var("CHUNK_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(120)
}

/// Issue #79: longer chunk timeout for "thinking" models. Heavy reasoners (deepseek-r1,
/// QwQ, glm-5, ...) go SILENT during reasoning — NIM emits no SSE events at all while the
/// model thinks — so the normal `CHUNK_TIMEOUT_SECS` (120s) cuts the stream off mid-thought
/// and forces CC to re-send the whole (often 60K+ token) request. Thinking models get a
/// longer budget. Default 300s, configurable via `THINKING_MODEL_CHUNK_TIMEOUT_SECS` (> 0).
pub(crate) fn thinking_model_chunk_timeout_secs() -> u64 {
    std::env::var("THINKING_MODEL_CHUNK_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(300)
}

/// Per-model streaming capabilities that affect timeout policy (COR-12).
/// Resolved from an EXACT model-id registry, never from substrings: a substring
/// heuristic both misclassified lookalikes and silently missed real reasoners.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct StreamingCapabilities {
    /// The model emits NO SSE events while it reasons (heavy silent reasoners), so the
    /// normal inter-chunk timeout would cut it off mid-thought. Gets the longer
    /// thinking-model chunk timeout.
    pub silent_reasoner: bool,
}

impl StreamingCapabilities {
    const fn standard() -> Self {
        Self { silent_reasoner: false }
    }

    const fn silent_reasoner() -> Self {
        Self { silent_reasoner: true }
    }
}

/// Explicit default for every model absent from the registry: a standard streaming
/// model that keeps emitting events. Absence from the registry is NOT evidence that a
/// model reasons silently.
const DEFAULT_STREAMING_CAPABILITIES: StreamingCapabilities = StreamingCapabilities::standard();

/// Exact model-id registry of stream capabilities (case-insensitive on the full id).
/// Deliberately small: extend only with ids verified against a live upstream. Every
/// unlisted id gets `DEFAULT_STREAMING_CAPABILITIES`.
fn streaming_capabilities(model: &str) -> Option<StreamingCapabilities> {
    match model.to_ascii_lowercase().as_str() {
        "deepseek-ai/deepseek-r1"
        | "qwen/qwq-32b"
        | "z-ai/glm-5.1"
        | "openai/o1-mini"
        | "o3-pro"
        | "thinkingmachines/inkling"
        | "nvidia/nemotron-3-ultra-550b-a55b" => Some(StreamingCapabilities::silent_reasoner()),
        _ => None,
    }
}

/// Issue #79 (COR-12): is this model a silent reasoner that needs a longer chunk
/// timeout? Exact registry lookup with an explicit default; no substring matching.
pub(crate) fn is_thinking_model(model: &str) -> bool {
    streaming_capabilities(model).unwrap_or(DEFAULT_STREAMING_CAPABILITIES).silent_reasoner
}

/// Issue #79: per-request chunk timeout. Thinking models get
/// `THINKING_MODEL_CHUNK_TIMEOUT_SECS`; everything else gets `CHUNK_TIMEOUT_SECS`.
pub(crate) fn resolve_chunk_timeout(model: &str) -> u64 {
    if is_thinking_model(model) {
        thinking_model_chunk_timeout_secs()
    } else {
        chunk_timeout_secs()
    }
}

/// Issue #83 (P0): first-byte (response-headers) timeout.
///
/// reqwest's `read_timeout` only fires AFTER the first byte is received, so an upstream
/// that accepts the TLS connection but never sends a response (model stall, e.g. a dead
/// or overloaded NIM model) would hang the request forever. We wrap the upstream
/// `send()` future in this timeout: `send()` resolves once the response headers arrive,
/// so this bounds time-to-first-byte WITHOUT capping the total stream duration (which is
/// why CR1/CR2 removed the global `.timeout()` for streaming).
///
/// Default 60s — generous enough for a legitimate model cold start, bounded so a stall
/// can never block Claude Code indefinitely. Configurable via
/// `UPSTREAM_FIRST_BYTE_TIMEOUT_SECS` (must be > 0; invalid/zero falls back to default).
pub(crate) fn first_byte_timeout_secs() -> u64 {
    std::env::var("UPSTREAM_FIRST_BYTE_TIMEOUT_SECS")
        .ok()
        .and_then(|v| v.parse().ok())
        .filter(|&v| v > 0)
        .unwrap_or(60)
}

/// Issue #67: priority-ordered fallback models (comma-separated upstream model ids in
/// `FALLBACK_MODELS`). When the primary model fails with a non-transient error
/// (5xx / model-not-found / EOL / stall — NOT 429 or auth), NEXUS retries the request
/// against the next model here before giving up, so one dead model cannot take down every
/// session mapped to it. Empty (default) = no fallback.
pub(crate) fn fallback_models() -> Vec<String> {
    std::env::var("FALLBACK_MODELS")
        .ok()
        .map(|s| s.split(',').map(|m| m.trim().to_string()).filter(|m| !m.is_empty()).collect())
        .unwrap_or_default()
}

/// Max fallback models to try per request (Issue #67: "max 2 fallbacks").
pub(crate) const MAX_FALLBACKS: usize = 2;

/// Issue #71: max total attempts for transport-level errors (connection refused, DNS
/// failure, TLS error). These are infrastructure issues that may resolve quickly (e.g. a
/// brief DNS blip), so we retry twice. The base delay is shorter than HTTP retries because
/// the upstream never received the request — there is no backpressure signal to respect.
const MAX_TRANSPORT_RETRIES: u32 = 3;
const TRANSPORT_BASE_DELAY_MS: u64 = 1000;

/// COR-13: bounded retries of a first-byte stall on the SAME model before falling back
/// or failing. Each retry costs another full first-byte timeout, so the budget stays
/// small; the fallback chain is the next line of defence.
pub(crate) const MAX_FIRST_BYTE_RETRIES: u32 = 2;
const FIRST_BYTE_RETRY_BASE_DELAY_MS: u64 = 500;
const FIRST_BYTE_RETRY_MAX_DELAY_MS: u64 = 2_000;

/// COR-13: backoff for the Nth first-byte stall retry (0-based), or `None` once the
/// bounded budget is spent. Pure policy so both retry loops share it and cannot loop
/// forever: `None` is terminal for the retry path, and the delay grows monotonically
/// up to a cap instead of unbounded exponential.
pub(crate) fn first_byte_retry_delay_ms(stall: u32) -> Option<u64> {
    if stall >= MAX_FIRST_BYTE_RETRIES {
        return None;
    }
    let exp = FIRST_BYTE_RETRY_BASE_DELAY_MS.saturating_mul(1u64 << stall.min(16));
    Some(exp.min(FIRST_BYTE_RETRY_MAX_DELAY_MS))
}

/// Whether an upstream HTTP status is fallback-eligible: a non-transient signal that THIS
/// model is unavailable and another might work. 429 (rate limit) is Retryable elsewhere;
/// 401/403 (auth) and 400 (bad request / context overflow) are config/input errors that a
/// different model cannot fix.
pub(crate) fn is_fallback_eligible_status(status: u16) -> bool {
    matches!(status, 500 | 502 | 503 | 504 | 404 | 410)
}

/// Issue #67: swap `openai_req.model` to the next fallback (within `MAX_FALLBACKS`).
/// Returns the new model name when a swap happened, or None when fallbacks are exhausted.
fn try_next_fallback(
    openai_req: &mut openai::OpenAIRequest,
    fallback_used: &mut usize,
) -> Option<String> {
    if *fallback_used >= MAX_FALLBACKS {
        return None;
    }
    let next = fallback_models().get(*fallback_used)?.clone();
    *fallback_used += 1;
    let prev = std::mem::replace(&mut openai_req.model, next.clone());
    // Effort is target-specific: clear it on unknown fallbacks and restore it only when the
    // new target has an exact capability entry.
    openai_req.reasoning_effort =
        crate::reasoning::activation::max_supported_effort(&next).map(str::to_string);
    tracing::warn!(
        "🔀 [fallback] model '{}' failed — falling back to '{}' (fallback {}/{})",
        prev,
        next,
        *fallback_used,
        MAX_FALLBACKS
    );
    Some(next)
}
pub(crate) const MAX_SSE_BUFFER: usize = 10 * 1024 * 1024; // 10MB safety limit for SSE buffer

/// Compute the clamped `max_tokens` for a retry on a clampable (`Fixable`) upstream error.
///
/// Issue #62: single source of truth for the retry-clamp decision that previously lived
/// duplicated in both the non-streaming (`resilient_send`) and streaming
/// (`resilient_send_raw`) loops — keeping one copy prevents the two from drifting (the
/// asymmetry this issue tracked, already unified for behavior by Issue #34 M9).
///
/// On an `input_tokens overflow` the safe limit is extracted from the NIM message and
/// reduced by a growing safety margin (NIM re-tokenization adds ~257 tokens per retry from
/// chat-template expansion); otherwise it falls back to halving. `current_max` is the
/// caller's current `max_tokens`; `stream_label` is "" or "[stream] " for log parity.
fn clamp_max_tokens_for_retry(
    status: reqwest::StatusCode,
    reason: &str,
    message: &str,
    current_max: u32,
    attempt: u32,
    stream_label: &str,
) -> u32 {
    if reason.contains("input_tokens overflow") {
        if let Some(safe) = extract_safe_max_tokens_from_error(message) {
            // Growing safety margin to absorb NIM re-tokenization drift (~257 tokens/retry).
            // The 1024 floor is intentionally below MIN_CLAMP_TOKENS: `safe` is already
            // floored at MIN_CLAMP_TOKENS inside extract_safe_max_tokens_from_error, so the
            // margin must be allowed to push the result below it; otherwise a near-full
            // context (safe ≈ MIN_CLAMP) would retry at ~the same value and re-overflow.
            // This sub-floor gives the re-tokenization margin real headroom to fit.
            let margin = 2048 + (attempt * 1024);
            let safe_with_margin = safe.saturating_sub(margin).max(1024);
            tracing::warn!(
                "🔧 {}input_tokens overflow (attempt {}/{}): NIM safe={}, margin={}, clamping max_tokens -> {}",
                stream_label, attempt, MAX_RETRIES, safe, margin, safe_with_margin
            );
            safe_with_margin
        } else {
            (current_max / 2).max(MIN_CLAMP_TOKENS)
        }
    } else {
        let halved = (current_max / 2).max(MIN_CLAMP_TOKENS);
        tracing::warn!(
            "🔧 {}{} [{}] (attempt {}/{}): clamping max_tokens {} -> {}",
            stream_label,
            status.as_u16(),
            reason,
            attempt,
            MAX_RETRIES,
            current_max,
            halved
        );
        halved
    }
}

/// Classify a reqwest transport error into a human-readable kind label for logging.
fn classify_transport_error(err: &reqwest::Error) -> &'static str {
    if err.is_connect() {
        "connect"
    } else if err.is_timeout() {
        "timeout"
    } else if err.is_request() {
        "request"
    } else if err.is_builder() {
        "builder"
    } else {
        "unknown"
    }
}

/// Resilient send for non-streaming: returns the parsed OpenAI response plus the
/// number of upstream models skipped by the fallback chain (0 = the primary served).
/// Auto-retries on 429 (rate limit) with exponential backoff.
/// Auto-clamps max_tokens on 400 (too large) and retries.
/// Issue #71: transport errors (connection refused, DNS, TLS) now enter the retry/fallback
/// pipeline instead of returning immediately.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resilient_send(
    client: &Client,
    config: &Config,
    openai_req: &mut openai::OpenAIRequest,
    upstream_name: &str,
    circuit_breaker: &crate::proxy::concurrency::CircuitBreaker,
    client_headers: &crate::proxy::headers::ClientHeaders,
) -> ProxyResult<(openai::OpenAIResponse, usize)> {
    let mut attempt: u32 = 0;
    let mut fallback_used: usize = 0; // Issue #67: fallback models tried so far
    let mut first_byte_stalls: u32 = 0; // COR-13: bounded same-model first-byte retries

    loop {
        attempt += 1;

        // S8: Fail-fast when server is draining — skip retries only, not first attempt
        if attempt > 1 && crate::IS_DRAINING.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!("Server is draining — skipping retry (attempt {})", attempt);
            return Err(crate::error::ProxyError::Upstream(
                "Server is shutting down — request not retried".to_string(),
            ));
        }

        // Issue #73: per-model circuit breaker — get CB for the current upstream model.
        // When fallback swaps the model, the next iteration picks up the right CB.
        let cb = circuit_breaker.get(&openai_req.model).await;
        let (allowed, generation) = cb.is_allowed().await;
        if !allowed {
            tracing::warn!(
                "Circuit breaker OPEN for model '{}' — trying fallback",
                openai_req.model
            );
            // CR feedback: try fallback models before giving up — a healthy fallback
            // should not be blocked by the primary model's open breaker.
            if try_next_fallback(openai_req, &mut fallback_used).is_some() {
                attempt = 0;
                continue;
            }
            return Err(ProxyError::Upstream(format!(
                "Service unavailable: circuit breaker open for model '{}' (no fallback available)",
                openai_req.model
            )));
        }

        let mut req_builder = client
            .post(config.get_upstream_url(upstream_name))
            .json(&*openai_req)
            .timeout(Duration::from_secs(300)); // P0: was 900s — must be < CC's API_TIMEOUT_MS (600s)

        if let Some(api_key) = &config.get_upstream_key(upstream_name) {
            req_builder = req_builder.header("Authorization", format!("Bearer {}", api_key));
        }

        // Issue #35: Forward anthropic-beta + anthropic-version to Anthropic upstreams
        if config.get_upstream_type(upstream_name) == UpstreamType::Anthropic {
            // Bug B: Forward merged betas (client + proxy minimum, deduplicated)
            // Bug C: Auto-resolved — no more hardcoded outdated beta value
            // User Decision Q1 (Option C): merge client + proxy betas
            // User Decision Q2 (Option B): always inject minimum set
            let beta = client_headers.resolve_anthropic_beta();
            let version = client_headers.resolve_anthropic_version();
            tracing::debug!(
                "📤 Forwarding to Anthropic upstream '{}': beta={}, version={}",
                upstream_name,
                beta,
                version
            );
            req_builder = req_builder.header("anthropic-beta", &beta);
            // Bug D: Forward anthropic-version with fallback
            // User Decision Q5 (Option A): forward with default
            req_builder = req_builder.header("anthropic-version", version);
        }

        let response = match tokio::time::timeout(
            Duration::from_secs(first_byte_timeout_secs()),
            req_builder.send(),
        )
        .await
        {
            Ok(Ok(resp)) => resp,
            Ok(Err(transport_err)) => {
                // Issue #71: transport errors (connection refused, DNS failure, TLS error)
                // previously bypassed ALL retry/classify/CB/fallback via `send_result?`.
                // Now they enter the same pipeline as HTTP errors.
                let kind = classify_transport_error(&transport_err);
                tracing::error!(
                    "⛔ [TRANSPORT] {} error sending to upstream '{}' (model '{}'): {} (attempt {}/{})",
                    kind,
                    upstream_name,
                    openai_req.model,
                    transport_err,
                    attempt,
                    MAX_TRANSPORT_RETRIES
                );

                // Try fallback chain — transport error = upstream unreachable = 502-equivalent
                if try_next_fallback(openai_req, &mut fallback_used).is_some() {
                    attempt = 0;
                    continue;
                }

                if attempt >= MAX_TRANSPORT_RETRIES {
                    // CodeRabbit (#133): charge the breaker only when the whole fallback chain
                    // + retries are exhausted, not once per failed attempt.
                    cb.record_failure(generation).await;
                    return Err(ProxyError::Upstream(format!(
                        "Transport {} error after {} attempts: {} (upstream '{}')",
                        kind, attempt, transport_err, upstream_name
                    )));
                }

                let delay = delay_with_jitter(TRANSPORT_BASE_DELAY_MS, attempt);
                tracing::warn!(
                    "🔄 [TRANSPORT] {} error (attempt {}/{}) — retrying in {}ms",
                    kind,
                    attempt,
                    MAX_TRANSPORT_RETRIES,
                    delay
                );
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = crate::SHUTDOWN_TOKEN.cancelled() => {
                        tracing::warn!("Server is draining — aborting transport retry");
                        return Err(ProxyError::Upstream(
                            "Server is shutting down — request not retried".to_string(),
                        ));
                    }
                }
                continue;
            }
            Err(_elapsed) => {
                // Issue #83 (P0): upstream stalled (no response headers within the first-byte
                // budget). The 300s builder timeout would still bound this eventually, but fail
                // fast so a stalled model can't tie up the request for a full 5 minutes.
                tracing::error!(
                    "⛔ first-byte timeout: upstream '{}' sent no response within {}s (model stall)",
                    upstream_name,
                    first_byte_timeout_secs()
                );
                // COR-13: retry the SAME model a bounded number of times with backoff
                // before touching the fallback chain. `None` is terminal, so this can
                // never loop forever.
                if let Some(delay) = first_byte_retry_delay_ms(first_byte_stalls) {
                    first_byte_stalls += 1;
                    crate::telemetry::metrics::record_first_byte_timeout(
                        &openai_req.model,
                        upstream_name,
                        "retry",
                    );
                    tracing::warn!(
                        "🔄 first-byte timeout (retry {}/{}) — retrying in {}ms",
                        first_byte_stalls,
                        MAX_FIRST_BYTE_RETRIES,
                        delay
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                        _ = crate::SHUTDOWN_TOKEN.cancelled() => {
                            tracing::warn!("Server is draining — aborting first-byte retry");
                            return Err(ProxyError::Upstream(
                                "Server is shutting down — request not retried".to_string(),
                            ));
                        }
                    }
                    continue;
                }
                // Issue #67: a stall means THIS model is unavailable — try a fallback model.
                if try_next_fallback(openai_req, &mut fallback_used).is_some() {
                    crate::telemetry::metrics::record_first_byte_timeout(
                        &openai_req.model,
                        upstream_name,
                        "fallback",
                    );
                    attempt = 0;
                    first_byte_stalls = 0;
                    continue;
                }
                crate::telemetry::metrics::record_first_byte_timeout(
                    &openai_req.model,
                    upstream_name,
                    "give_up",
                );
                // CodeRabbit (#133): charge the breaker only when the whole fallback chain is
                // exhausted, not once per stalled model — avoids tripping it prematurely when a
                // single request stalls across multiple models.
                cb.record_failure(generation).await;
                return Err(ProxyError::Upstream(format!(
                    "Upstream '{}' stalled: no response within {}s (model unavailable)",
                    upstream_name,
                    first_byte_timeout_secs()
                )));
            }
        };
        let status = response.status();

        if status.is_success() {
            // Issue #119: read the body first so a degenerate/empty 200 (which NIM returns
            // when input+max_tokens leave no room) becomes a clear, non-retriable
            // ContextOverflow (400 -> /compact) instead of an opaque
            // "502 HTTP error: error decoding response body".
            let body = response.bytes().await?;
            let resp: openai::OpenAIResponse = serde_json::from_slice(&body).map_err(|e| {
                let body_str = String::from_utf8_lossy(&body);
                let preview = crate::str_utils::safe_truncate(&body_str, 300);
                tracing::error!(
                    "[DECODE] non-streaming 200 body undecodable: {e} | body: {preview}"
                );
                ProxyError::ContextOverflow(
                    "Upstream returned an undecodable response (likely empty — the context is \
                     too full to leave room for output). Use /compact to reduce context."
                        .to_string(),
                )
            })?;
            if resp.choices.is_empty() {
                tracing::warn!(
                    "[DECODE] non-streaming upstream returned empty choices (degenerate 200 — \
                     context too full for model {})",
                    openai_req.model
                );
                return Err(ProxyError::ContextOverflow(
                    "Upstream returned an empty response (no choices) — the request left no room \
                     for output. Use /compact to reduce context."
                        .to_string(),
                ));
            }
            // Only a genuinely usable body counts as success (Issue #119): record health and
            // clear overflow history AFTER validation — never on a degenerate/empty 200.
            cb.record_success(generation).await;
            OverflowLoopTracker::reset_tracker(&openai_req.model);
            if attempt > 1 {
                tracing::info!("🔄 Request succeeded on attempt #{}", attempt);
            }
            return Ok((resp, fallback_used));
        }

        let error_text = response.text().await.unwrap_or_else(|_| "Unknown error".to_string());

        // === Smart Retry: 3-Layer Error Classification ===
        let upstream_err = parse_upstream_error(status.as_u16(), &error_text);
        tracing::debug!(
            "[SCAN] Parsed error: status={}, type={:?}, param={:?}, msg={}",
            upstream_err.status,
            upstream_err.error_type,
            upstream_err.param,
            crate::str_utils::safe_truncate(&upstream_err.message, 100)
        );

        let class = classify_error(&upstream_err);
        tracing::debug!("🧠 Classified: {:?} (status={})", class, status.as_u16());
        // Issue #76: per-upstream-model error metric (recorded per attempt — surfaces
        // transient upstream flakiness even when a retry ultimately succeeds).
        crate::telemetry::metrics::record_upstream_error(
            &openai_req.model,
            upstream_name,
            class.reason(),
        );

        match class {
            ErrorClass::Retryable { base_delay_ms, max_retries, reason } => {
                // Issue #67: a 5xx is a model-availability signal. If a fallback model is
                // configured, switch to it on the first such failure instead of burning the
                // full (slow, backoff-growing) retry budget on a likely-dead model — CC would
                // time out first. Falls through to the normal retry/exhaust path when no
                // fallback is configured or all fallbacks have been used.
                if is_fallback_eligible_status(status.as_u16())
                    && try_next_fallback(openai_req, &mut fallback_used).is_some()
                {
                    attempt = 0;
                    continue;
                }
                if attempt >= max_retries {
                    // Only record ONE CB failure when ALL retries are exhausted.
                    // Internal retries are self-healing — they must not individually
                    // trip the breaker (3 retries of 1 request ≠ 3 separate failures).
                    cb.record_failure(generation).await;
                    tracing::error!(
                        "⛔ {} [{}]: exhausted {} retries — giving up",
                        status.as_u16(),
                        reason,
                        max_retries
                    );
                    return Err(ProxyError::Upstream(format!(
                        "{} after {} retries ({}): {}",
                        status,
                        max_retries,
                        reason,
                        crate::str_utils::safe_truncate(&upstream_err.message, 300)
                    )));
                }
                let delay = delay_with_jitter(base_delay_ms, attempt);
                tracing::warn!(
                    "🔄 {} [{}] (attempt {}/{}) — retrying in {}ms",
                    status.as_u16(),
                    reason,
                    attempt,
                    max_retries,
                    delay
                );
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = crate::SHUTDOWN_TOKEN.cancelled() => {
                        tracing::warn!("Server is draining — aborting retry backoff");
                        return Err(ProxyError::Upstream(
                            "Server is shutting down — request not retried".to_string(),
                        ));
                    }
                }
                continue;
            }
            ErrorClass::Fixable { reason } => {
                // Issue #63/#88: Tool schema format mismatch — strip tools and retry
                let error_msg = upstream_err.message.to_lowercase();
                if (error_msg.contains("missing field")
                    || error_msg.contains("deserialize")
                    || error_msg.contains("schema"))
                    && attempt <= MAX_RETRIES
                {
                    tracing::warn!(
                        "Tool schema mismatch (attempt {}/{}): {} -- retrying WITHOUT tools",
                        attempt,
                        MAX_RETRIES,
                        reason
                    );
                    openai_req.tools = None;
                    openai_req.tool_choice = None;
                    continue;
                }
                if attempt >= MAX_RETRIES {
                    // v10.2: If we exhausted retries on input_tokens overflow, it's truly full
                    if reason.contains("input_tokens overflow") {
                        return Err(ProxyError::ContextOverflow(format!(
                            "Context window full: {}. Use /compact to reduce context.",
                            crate::str_utils::safe_truncate(&upstream_err.message, 300)
                        )));
                    }
                    tracing::error!(
                        "⛔ Fixable [{}]: exhausted {} retries — giving up",
                        reason,
                        MAX_RETRIES
                    );
                    return Err(ProxyError::Upstream(format!(
                        "Fixable error after {} retries ({}): {}",
                        MAX_RETRIES,
                        reason,
                        crate::str_utils::safe_truncate(&upstream_err.message, 300)
                    )));
                }
                // FIX 4: Check for overflow loop pattern before retrying
                if reason.contains("input_tokens overflow") {
                    let real_input = error_regexes()
                        .input_tokens
                        .captures(&upstream_err.message)
                        .and_then(|c| c.get(1)?.as_str().parse::<u32>().ok())
                        .unwrap_or(0);
                    if real_input > 0
                        && OverflowLoopTracker::check_overflow_loop(&openai_req.model, real_input)
                    {
                        tracing::warn!(
                            "[LAUNCH] Overflow loop detected for model {} at ~{}K tokens — forcing ContextOverflow",
                            openai_req.model,
                            real_input / 1000
                        );
                        return Err(ProxyError::ContextOverflow(format!(
                            "Overflow loop detected: {} consecutive overflows at ~{}K tokens for {}. Use /compact to reduce context.",
                            3,
                            real_input / 1000,
                            openai_req.model
                        )));
                    }
                }
                // Issue #34 M9 / #62: precise extraction unified across both retry paths.
                let current = openai_req.max_tokens.unwrap_or(64000);
                openai_req.max_tokens = Some(clamp_max_tokens_for_retry(
                    status,
                    reason,
                    &upstream_err.message,
                    current,
                    attempt,
                    "",
                ));
                continue;
            }
            ErrorClass::Fatal { reason } => {
                tracing::error!(
                    "💀 {} [{}]: {}",
                    status.as_u16(),
                    reason,
                    crate::str_utils::safe_truncate(&upstream_err.message, 500)
                );
                // v6.1/v10.2: input_tokens overflow -> try to extract safe max_tokens
                if reason.contains("input_tokens overflow") {
                    return Err(ProxyError::ContextOverflow(format!(
                        "Context window full: {}. Use /compact to reduce context.",
                        crate::str_utils::safe_truncate(&upstream_err.message, 300)
                    )));
                }
                // Issue #67: a non-transient failure (5xx / model-not-found / EOL) means THIS
                // model is unavailable — try a fallback before giving up. Auth (401/403) and
                // bad-request/overflow (400) are excluded: a different model cannot fix them.
                if is_fallback_eligible_status(status.as_u16())
                    && try_next_fallback(openai_req, &mut fallback_used).is_some()
                {
                    attempt = 0;
                    continue;
                }
                return Err(ProxyError::Upstream(format!(
                    "Fatal {} ({}): {}",
                    status,
                    reason,
                    crate::str_utils::safe_truncate(&upstream_err.message, 300)
                )));
            }
        }
    }
}

/// Resilient send for streaming: returns raw reqwest::Response (not parsed) plus the
/// circuit-breaker generation it was admitted under.
/// Same retry logic as resilient_send but returns the response for streaming, the
/// circuit-breaker generation it was admitted under, and the fallback count.
/// Issue #71: transport errors now enter the retry/fallback pipeline.
/// COR-20: success is NOT recorded here — the caller records it when the STREAM
/// completes, so a response whose body breaks mid-stream is not counted as healthy.
#[allow(clippy::too_many_arguments)]
pub(crate) async fn resilient_send_raw(
    client: &Client,
    config: &Config,
    openai_req: &mut openai::OpenAIRequest,
    upstream_name: &str,
    circuit_breaker: &crate::proxy::concurrency::CircuitBreaker,
    client_headers: &crate::proxy::headers::ClientHeaders,
) -> ProxyResult<(reqwest::Response, u32, usize)> {
    let mut attempt: u32 = 0;
    let mut fallback_used: usize = 0; // Issue #67: fallback models tried so far
    let mut first_byte_stalls: u32 = 0; // COR-13: bounded same-model first-byte retries

    loop {
        attempt += 1;

        // S8: Fail-fast when server is draining — skip retries only, not first attempt
        if attempt > 1 && crate::IS_DRAINING.load(std::sync::atomic::Ordering::Relaxed) {
            tracing::warn!("Server is draining — skipping retry (attempt {})", attempt);
            return Err(crate::error::ProxyError::Upstream(
                "Server is shutting down — request not retried".to_string(),
            ));
        }

        // Issue #73: per-model circuit breaker
        let cb = circuit_breaker.get(&openai_req.model).await;
        let (allowed, generation) = cb.is_allowed().await;
        if !allowed {
            tracing::warn!(
                "Circuit breaker OPEN for model '{}' — trying fallback",
                openai_req.model
            );
            if try_next_fallback(openai_req, &mut fallback_used).is_some() {
                attempt = 0;
                continue;
            }
            return Err(ProxyError::Upstream(format!(
                "Service unavailable: circuit breaker open for model '{}' (no fallback available)",
                openai_req.model
            )));
        }
        let mut req_builder = client
            .post(config.get_upstream_url(upstream_name))
            .json(&*openai_req)
            // CR1-fix: No per-request timeout for streaming.
            // Protection: read_timeout(120s) on client + CHUNK_TIMEOUT in streaming.rs
            // CR2-fix: Force HTTP/1.1 — NIM sends HTTP/2 GOAWAY that kills long streams.
            // HTTP/1.1 uses a dedicated TCP connection with no multiplexing interference.
            .version(reqwest::Version::HTTP_11);

        if let Some(api_key) = &config.get_upstream_key(upstream_name) {
            req_builder = req_builder.header("Authorization", format!("Bearer {}", api_key));
        }

        // Issue #35: Forward anthropic-beta + anthropic-version to Anthropic upstreams
        if config.get_upstream_type(upstream_name) == UpstreamType::Anthropic {
            let beta = client_headers.resolve_anthropic_beta();
            let version = client_headers.resolve_anthropic_version();
            tracing::debug!(
                "📤 [stream] Forwarding to Anthropic upstream '{}': beta={}, version={}",
                upstream_name,
                beta,
                version
            );
            req_builder = req_builder.header("anthropic-beta", &beta);
            req_builder = req_builder.header("anthropic-version", version);
        }

        let response = match tokio::time::timeout(
            Duration::from_secs(first_byte_timeout_secs()),
            req_builder.send(),
        )
        .await
        {
            Ok(Ok(resp)) => resp,
            Ok(Err(transport_err)) => {
                // Issue #71: transport errors now enter the retry/fallback pipeline
                // instead of returning immediately via `send_result?`.
                let kind = classify_transport_error(&transport_err);
                tracing::error!(
                    "⛔ [stream] [TRANSPORT] {} error sending to upstream '{}' (model '{}'): {} (attempt {}/{})",
                    kind,
                    upstream_name,
                    openai_req.model,
                    transport_err,
                    attempt,
                    MAX_TRANSPORT_RETRIES
                );

                // Try fallback chain — transport error = upstream unreachable = 502-equivalent
                if try_next_fallback(openai_req, &mut fallback_used).is_some() {
                    attempt = 0;
                    continue;
                }

                if attempt >= MAX_TRANSPORT_RETRIES {
                    cb.record_failure(generation).await;
                    return Err(ProxyError::Upstream(format!(
                        "Transport {} error after {} attempts: {} (upstream '{}')",
                        kind, attempt, transport_err, upstream_name
                    )));
                }

                let delay = delay_with_jitter(TRANSPORT_BASE_DELAY_MS, attempt);
                tracing::warn!(
                    "🔄 [stream] [TRANSPORT] {} error (attempt {}/{}) — retrying in {}ms",
                    kind,
                    attempt,
                    MAX_TRANSPORT_RETRIES,
                    delay
                );
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = crate::SHUTDOWN_TOKEN.cancelled() => {
                        tracing::warn!("Server is draining — aborting transport retry");
                        return Err(ProxyError::Upstream(
                            "Server is shutting down — request not retried".to_string(),
                        ));
                    }
                }
                continue;
            }
            Err(_elapsed) => {
                // Issue #83 (P0): the upstream accepted the connection but sent no response
                // headers within the first-byte budget (model stall). Without this the stream
                // hangs forever — reqwest's read_timeout only fires AFTER the first byte.
                tracing::error!(
                    "⛔ [stream] first-byte timeout: upstream '{}' sent no response within {}s (model stall)",
                    upstream_name,
                    first_byte_timeout_secs()
                );
                // COR-13: bounded same-model retries with backoff before the fallback chain.
                if let Some(delay) = first_byte_retry_delay_ms(first_byte_stalls) {
                    first_byte_stalls += 1;
                    crate::telemetry::metrics::record_first_byte_timeout(
                        &openai_req.model,
                        upstream_name,
                        "retry",
                    );
                    tracing::warn!(
                        "🔄 [stream] first-byte timeout (retry {}/{}) — retrying in {}ms",
                        first_byte_stalls,
                        MAX_FIRST_BYTE_RETRIES,
                        delay
                    );
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                        _ = crate::SHUTDOWN_TOKEN.cancelled() => {
                            tracing::warn!("Server is draining — aborting first-byte retry");
                            return Err(ProxyError::Upstream(
                                "Server is shutting down — request not retried".to_string(),
                            ));
                        }
                    }
                    continue;
                }
                // Issue #67: a stall means THIS model is unavailable — try a fallback model.
                if try_next_fallback(openai_req, &mut fallback_used).is_some() {
                    crate::telemetry::metrics::record_first_byte_timeout(
                        &openai_req.model,
                        upstream_name,
                        "fallback",
                    );
                    attempt = 0;
                    first_byte_stalls = 0;
                    continue;
                }
                crate::telemetry::metrics::record_first_byte_timeout(
                    &openai_req.model,
                    upstream_name,
                    "give_up",
                );
                // CodeRabbit (#133): charge the breaker only when the whole fallback chain is
                // exhausted, not once per stalled model — avoids tripping it prematurely when a
                // single request stalls across multiple models.
                cb.record_failure(generation).await;
                return Err(ProxyError::Upstream(format!(
                    "Upstream '{}' stalled: no response within {}s (model unavailable)",
                    upstream_name,
                    first_byte_timeout_secs()
                )));
            }
        };
        let status = response.status();

        if status.is_success() {
            // COR-20: do NOT record success on headers alone. The caller owns the
            // stream and records the breaker outcome when it completes (or fails).
            OverflowLoopTracker::reset_tracker(&openai_req.model);
            if attempt > 1 {
                tracing::info!("🔄 Streaming request succeeded on attempt #{}", attempt);
            }
            return Ok((response, generation, fallback_used));
        }

        let error_text = response.text().await.unwrap_or_else(|_| "Unknown error".to_string());

        // === Smart Retry: 3-Layer Error Classification [stream] ===
        let upstream_err = parse_upstream_error(status.as_u16(), &error_text);
        tracing::debug!(
            "[SCAN] [stream] Parsed error: status={}, type={:?}, param={:?}, msg={}",
            upstream_err.status,
            upstream_err.error_type,
            upstream_err.param,
            crate::str_utils::safe_truncate(&upstream_err.message, 100)
        );

        let class = classify_error(&upstream_err);
        tracing::debug!("🧠 [stream] Classified: {:?} (status={})", class, status.as_u16());
        // Issue #76: per-upstream-model error metric (recorded per attempt — surfaces
        // transient upstream flakiness even when a retry ultimately succeeds).
        crate::telemetry::metrics::record_upstream_error(
            &openai_req.model,
            upstream_name,
            class.reason(),
        );

        match class {
            ErrorClass::Retryable { base_delay_ms, max_retries, reason } => {
                // Issue #67: a 5xx is a model-availability signal. If a fallback model is
                // configured, switch to it on the first such failure instead of burning the
                // full (slow, backoff-growing) retry budget on a likely-dead model — CC would
                // time out first. Falls through to the normal retry/exhaust path when no
                // fallback is configured or all fallbacks have been used.
                if is_fallback_eligible_status(status.as_u16())
                    && try_next_fallback(openai_req, &mut fallback_used).is_some()
                {
                    attempt = 0;
                    continue;
                }
                if attempt >= max_retries {
                    // Only record ONE CB failure when ALL retries are exhausted.
                    // Internal retries are self-healing — they must not individually
                    // trip the breaker (3 retries of 1 request ≠ 3 separate failures).
                    cb.record_failure(generation).await;
                    tracing::error!(
                        "⛔ [stream] {} [{}]: exhausted {} retries — giving up",
                        status.as_u16(),
                        reason,
                        max_retries
                    );
                    return Err(ProxyError::Upstream(format!(
                        "{} after {} retries ({}): {}",
                        status,
                        max_retries,
                        reason,
                        crate::str_utils::safe_truncate(&upstream_err.message, 300)
                    )));
                }
                let delay = delay_with_jitter(base_delay_ms, attempt);
                tracing::warn!(
                    "🔄 [stream] {} [{}] (attempt {}/{}) — retrying in {}ms",
                    status.as_u16(),
                    reason,
                    attempt,
                    max_retries,
                    delay
                );
                tokio::select! {
                    _ = tokio::time::sleep(Duration::from_millis(delay)) => {}
                    _ = crate::SHUTDOWN_TOKEN.cancelled() => {
                        tracing::warn!("Server is draining — aborting retry backoff");
                        return Err(ProxyError::Upstream(
                            "Server is shutting down — request not retried".to_string(),
                        ));
                    }
                }
                continue;
            }
            ErrorClass::Fixable { reason } => {
                // Issue #63/#88: Tool schema format mismatch — strip tools and retry
                let error_msg = upstream_err.message.to_lowercase();
                if (error_msg.contains("missing field")
                    || error_msg.contains("deserialize")
                    || error_msg.contains("schema"))
                    && attempt <= MAX_RETRIES
                {
                    tracing::warn!(
                        "Tool schema mismatch (attempt {}/{}): {} -- retrying WITHOUT tools",
                        attempt,
                        MAX_RETRIES,
                        reason
                    );
                    openai_req.tools = None;
                    openai_req.tool_choice = None;
                    continue;
                }
                if attempt >= MAX_RETRIES {
                    // v10.2: If we exhausted retries on input_tokens overflow, it's truly full
                    if reason.contains("input_tokens overflow") {
                        return Err(ProxyError::ContextOverflow(format!(
                            "Context window full: {}. Use /compact to reduce context.",
                            crate::str_utils::safe_truncate(&upstream_err.message, 300)
                        )));
                    }
                    tracing::error!(
                        "⛔ [stream] Fixable [{}]: exhausted {} retries — giving up",
                        reason,
                        MAX_RETRIES
                    );
                    return Err(ProxyError::Upstream(format!(
                        "Fixable error after {} retries ({}): {}",
                        MAX_RETRIES,
                        reason,
                        crate::str_utils::safe_truncate(&upstream_err.message, 300)
                    )));
                }
                // FIX 4: Check for overflow loop pattern before retrying
                if reason.contains("input_tokens overflow") {
                    let real_input = error_regexes()
                        .input_tokens
                        .captures(&upstream_err.message)
                        .and_then(|c| c.get(1)?.as_str().parse::<u32>().ok())
                        .unwrap_or(0);
                    if real_input > 0
                        && OverflowLoopTracker::check_overflow_loop(&openai_req.model, real_input)
                    {
                        tracing::warn!(
                            "[LAUNCH] [stream] Overflow loop detected for model {} at ~{}K tokens — forcing ContextOverflow",
                            openai_req.model,
                            real_input / 1000
                        );
                        return Err(ProxyError::ContextOverflow(format!(
                            "Overflow loop detected: {} consecutive overflows at ~{}K tokens for {}. Use /compact to reduce context.",
                            3,
                            real_input / 1000,
                            openai_req.model
                        )));
                    }
                }
                // Issue #34 M9 / #62: precise extraction unified across both retry paths.
                let current = openai_req.max_tokens.unwrap_or(64000);
                openai_req.max_tokens = Some(clamp_max_tokens_for_retry(
                    status,
                    reason,
                    &upstream_err.message,
                    current,
                    attempt,
                    "[stream] ",
                ));
                continue;
            }
            ErrorClass::Fatal { reason } => {
                tracing::error!(
                    "💀 [stream] {} [{}]: {}",
                    status.as_u16(),
                    reason,
                    crate::str_utils::safe_truncate(&upstream_err.message, 500)
                );
                // v6.1/v10.2: input_tokens overflow -> 400 (CC won't retry)
                if reason.contains("input_tokens overflow") {
                    return Err(ProxyError::ContextOverflow(format!(
                        "Context window full: {}. Use /compact to reduce context.",
                        crate::str_utils::safe_truncate(&upstream_err.message, 300)
                    )));
                }
                // Issue #67: a non-transient failure (5xx / model-not-found / EOL) means THIS
                // model is unavailable — try a fallback before giving up. Auth (401/403) and
                // bad-request/overflow (400) are excluded: a different model cannot fix them.
                if is_fallback_eligible_status(status.as_u16())
                    && try_next_fallback(openai_req, &mut fallback_used).is_some()
                {
                    attempt = 0;
                    continue;
                }
                return Err(ProxyError::Upstream(format!(
                    "Fatal {} ({}): {}",
                    status,
                    reason,
                    crate::str_utils::safe_truncate(&upstream_err.message, 300)
                )));
            }
        }
    }
}

#[cfg(test)]
mod anthropic_header_tests {
    use crate::proxy::headers::ClientHeaders;

    #[test]
    fn test_anthropic_headers_sent_to_anthropic_upstream() {
        // Verify that when upstream type is Anthropic, headers would be set
        let ch = ClientHeaders {
            anthropic_beta: Some("interleaved-thinking-2025-05-14".into()),
            anthropic_version: Some("2024-10-22".into()),
        };
        let beta = ch.resolve_anthropic_beta();
        let version = ch.resolve_anthropic_version();

        // Beta should include proxy minimum + client betas
        assert!(beta.contains("prompt-caching-scope-2026-01-05"));
        assert!(beta.contains("interleaved-thinking-2025-05-14"));

        // Version should be forwarded
        assert_eq!(version, "2024-10-22");
    }

    #[test]
    fn test_anthropic_headers_default_version() {
        // When client doesn't send anthropic-version, default is used
        let ch = ClientHeaders { anthropic_beta: None, anthropic_version: None };

        assert_eq!(ch.resolve_anthropic_version(), "2023-06-01");
        assert_eq!(ch.resolve_anthropic_beta(), "prompt-caching-scope-2026-01-05");
    }

    #[test]
    fn test_beta_merge_with_per_route_type() {
        // When global=NIM but bigmodel=Anthropic, only bigmodel gets betas
        // This is tested by get_upstream_type() — if it returns Anthropic,
        // the headers code runs. If it returns NIM, the headers code doesn't run.
        // Here we verify the header resolution logic itself.
        let ch = ClientHeaders {
            anthropic_beta: Some("compact-2026-01-12".into()),
            anthropic_version: None,
        };
        let beta = ch.resolve_anthropic_beta();

        assert!(beta.contains("prompt-caching-scope-2026-01-05"));
        assert!(beta.contains("compact-2026-01-12"));
    }
}

#[cfg(test)]
mod clamp_max_tokens_tests {
    use super::clamp_max_tokens_for_retry;
    use reqwest::StatusCode;

    #[test]
    fn non_overflow_halves_above_floor() {
        let got = clamp_max_tokens_for_retry(
            StatusCode::TOO_MANY_REQUESTS,
            "rate_limit",
            "",
            64000,
            1,
            "",
        );
        assert_eq!(got, 32000);
    }

    #[test]
    fn halving_respects_min_clamp_floor() {
        // 5000 / 2 = 2500 -> floored to MIN_CLAMP_TOKENS (4096). Stream label is cosmetic.
        let got = clamp_max_tokens_for_retry(
            StatusCode::BAD_REQUEST,
            "too_large",
            "",
            5000,
            1,
            "[stream] ",
        );
        assert_eq!(got, 4096);
    }

    #[test]
    fn overflow_uses_precise_extraction_not_halving() {
        // input=100000, limit=200000 -> safe=99744; attempt=1 margin=3072 -> 96672.
        let msg = "You passed 100000 input tokens and requested 64000 output tokens. \
                   However, the model's context length is only 200000 tokens";
        let got = clamp_max_tokens_for_retry(
            StatusCode::BAD_REQUEST,
            "input_tokens overflow",
            msg,
            64000,
            1,
            "",
        );
        assert_eq!(got, 96672, "must use precise extraction, not crude halving");
        assert_ne!(got, 32000, "crude halving (64000/2) would be wrong here");
    }

    #[test]
    fn overflow_without_parseable_message_falls_back_to_halving() {
        let got = clamp_max_tokens_for_retry(
            StatusCode::BAD_REQUEST,
            "input_tokens overflow",
            "no parseable numbers here",
            64000,
            2,
            "",
        );
        assert_eq!(got, 32000);
    }

    #[test]
    fn overflow_margin_may_clamp_below_min_clamp_floor() {
        // Intentional (regression guard): `safe` is already floored at MIN_CLAMP_TOKENS by
        // extraction, so the re-tokenization margin is allowed to push the retry BELOW
        // MIN_CLAMP (floor is 1024, not MIN_CLAMP_TOKENS) to actually fit a near-full
        // context. input=126976, limit=131072 -> safe=max(3840,4096)=4096; attempt=2 ->
        // margin=4096 -> 4096-4096=0 -> floored to 1024. Raising this floor to MIN_CLAMP
        // would make the retry request ~the same budget and re-overflow.
        let msg = "You passed 126976 input tokens and requested 64000 output tokens. \
                   However, the model's context length is only 131072 tokens";
        let got = clamp_max_tokens_for_retry(
            StatusCode::BAD_REQUEST,
            "input_tokens overflow",
            msg,
            64000,
            2,
            "",
        );
        assert_eq!(got, 1024, "margin must be able to push below MIN_CLAMP_TOKENS to fit");
    }
}

#[cfg(test)]
mod first_byte_timeout_tests {
    use super::first_byte_timeout_secs;

    /// Save/restore the single env var this test touches so it is order-independent.
    fn with_env<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        let key = "UPSTREAM_FIRST_BYTE_TIMEOUT_SECS";
        let prev = std::env::var(key).ok();
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        let out = f();
        match prev {
            Some(p) => std::env::set_var(key, p),
            None => std::env::remove_var(key),
        }
        out
    }

    #[test]
    fn default_and_overrides() {
        // Default 60s when unset.
        assert_eq!(with_env(None, first_byte_timeout_secs), 60);
        // Honoured when valid.
        assert_eq!(with_env(Some("30"), first_byte_timeout_secs), 30);
        // Zero and invalid fall back to the default — a 0s budget would abort every request.
        assert_eq!(with_env(Some("0"), first_byte_timeout_secs), 60);
        assert_eq!(with_env(Some("garbage"), first_byte_timeout_secs), 60);
    }
}

#[cfg(test)]
mod fallback_tests {
    use super::{fallback_models, is_fallback_eligible_status, try_next_fallback, MAX_FALLBACKS};
    use crate::models::openai::OpenAIRequest;

    fn with_fallbacks<T>(value: Option<&str>, f: impl FnOnce() -> T) -> T {
        // FALLBACK_MODELS is process-global; serialize with every other env-mutating test.
        let _guard =
            crate::proxy::TEST_ENV_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let key = "FALLBACK_MODELS";
        let prev = std::env::var(key).ok();
        match value {
            Some(v) => std::env::set_var(key, v),
            None => std::env::remove_var(key),
        }
        let out = f();
        match prev {
            Some(p) => std::env::set_var(key, p),
            None => std::env::remove_var(key),
        }
        out
    }

    fn req(model: &str) -> OpenAIRequest {
        OpenAIRequest {
            model: model.to_string(),
            messages: vec![],
            max_tokens: None,
            temperature: None,
            top_p: None,
            stop: None,
            stream: None,
            stream_options: None,
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            chat_template_kwargs: None,
            reasoning_effort: None,
            thinking: None,
            response_format: None,
            top_k: None,
            metadata: None,
            context_management: None,
        }
    }

    #[test]
    fn eligible_status_only_non_transient() {
        for s in [500, 502, 503, 504, 404, 410] {
            assert!(is_fallback_eligible_status(s), "{s} should be fallback-eligible");
        }
        // 429 (retryable), auth (401/403), bad-request/overflow (400), success (200) must NOT.
        for s in [200, 400, 401, 403, 429] {
            assert!(!is_fallback_eligible_status(s), "{s} must NOT be fallback-eligible");
        }
    }

    // All FALLBACK_MODELS-dependent assertions run in one test so the process-wide env var is
    // never mutated concurrently by a sibling test.
    #[test]
    fn fallback_parsing_and_swap() {
        // Default: no fallbacks.
        assert_eq!(with_fallbacks(None, fallback_models), Vec::<String>::new());
        // Parse, trim, and drop empty entries.
        assert_eq!(
            with_fallbacks(Some("a, b ,, c"), fallback_models),
            vec!["a".to_string(), "b".to_string(), "c".to_string()]
        );
        // Swaps in priority order and stops at MAX_FALLBACKS (2) even if more are configured.
        with_fallbacks(Some("m1,m2,m3"), || {
            let mut r = req("primary");
            let mut used = 0usize;
            assert_eq!(try_next_fallback(&mut r, &mut used).as_deref(), Some("m1"));
            assert_eq!(r.model, "m1");
            assert_eq!(try_next_fallback(&mut r, &mut used).as_deref(), Some("m2"));
            assert_eq!(r.model, "m2");
            assert_eq!(MAX_FALLBACKS, 2);
            assert_eq!(try_next_fallback(&mut r, &mut used), None, "must stop at MAX_FALLBACKS");
            assert_eq!(r.model, "m2", "model unchanged once fallbacks are exhausted");
        });
        // No fallbacks configured -> None, model untouched.
        with_fallbacks(None, || {
            let mut r = req("primary");
            let mut used = 0usize;
            assert_eq!(try_next_fallback(&mut r, &mut used), None);
            assert_eq!(r.model, "primary");
        });
    }

    #[test]
    fn fallback_recomputes_target_effort() {
        with_fallbacks(Some("other,nvidia/nemotron-3-ultra-550b-a55b"), || {
            let mut r = req("primary");
            r.reasoning_effort = Some("high".to_string());
            let mut used = 0usize;

            assert_eq!(try_next_fallback(&mut r, &mut used).as_deref(), Some("other"));
            assert_eq!(r.reasoning_effort, None, "unknown fallback must clear effort");
            assert_eq!(
                try_next_fallback(&mut r, &mut used).as_deref(),
                Some("nvidia/nemotron-3-ultra-550b-a55b")
            );
            assert_eq!(r.reasoning_effort.as_deref(), Some("high"));
        });
    }
}

#[cfg(test)]
mod thinking_timeout_tests {
    use super::{is_thinking_model, resolve_chunk_timeout, thinking_model_chunk_timeout_secs};

    #[test]
    fn registry_flags_known_silent_reasoners() {
        for m in [
            "deepseek-ai/deepseek-r1",
            "qwen/qwq-32b",
            "z-ai/glm-5.1",
            "openai/o1-mini",
            "o3-pro",
            "thinkingmachines/inkling",
            "nvidia/nemotron-3-ultra-550b-a55b",
        ] {
            assert!(is_thinking_model(m), "{m} is catalogued as a silent reasoner");
        }
        // Exact full id, case-insensitive: capitalization alone must not change policy.
        assert!(is_thinking_model("ThinkingMachines/Inkling"));
    }

    #[test]
    fn lookalike_models_do_not_inherit_by_substring() {
        // The old substring heuristic classified every one of these as a silent reasoner
        // (or would have). Only exact registry ids may match.
        for m in [
            "deepseek-ai/deepseek-r1-distill-qwen-7b",
            "my-qwq-clone",
            "z-ai/glm-5-turbo",
            "openai/o1-mini-fake",
            "not-o3-pro",
            "nvidia/nemotron-3-super",
            "inkling-mini",
            "qwen/qwen3-coder",
            "moonshotai/kimi-k2.6",
        ] {
            assert!(!is_thinking_model(m), "{m} must NOT match the registry by substring");
        }
    }

    #[test]
    fn resolve_uses_longer_timeout_for_registered_reasoner() {
        // Save/restore the two env vars this test touches (no sibling test reads them).
        let _guard =
            crate::proxy::TEST_ENV_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev_t = std::env::var("THINKING_MODEL_CHUNK_TIMEOUT_SECS").ok();
        let prev_c = std::env::var("CHUNK_TIMEOUT_SECS").ok();
        std::env::remove_var("THINKING_MODEL_CHUNK_TIMEOUT_SECS");
        std::env::remove_var("CHUNK_TIMEOUT_SECS");

        assert_eq!(thinking_model_chunk_timeout_secs(), 300, "default thinking timeout is 300s");
        assert_eq!(resolve_chunk_timeout("thinkingmachines/inkling"), 300, "registered gets 300s");
        assert_eq!(resolve_chunk_timeout("nvidia/nemotron-3-ultra-550b-a55b"), 300);
        assert_eq!(resolve_chunk_timeout("nvidia/nemotron-3-super"), 120, "unlisted gets 120s");
        assert_eq!(resolve_chunk_timeout("moonshotai/kimi-k2.6"), 120);

        // Env override still wins for registered and unlisted models alike.
        std::env::set_var("THINKING_MODEL_CHUNK_TIMEOUT_SECS", "450");
        std::env::set_var("CHUNK_TIMEOUT_SECS", "90");
        assert_eq!(resolve_chunk_timeout("thinkingmachines/inkling"), 450);
        assert_eq!(resolve_chunk_timeout("nvidia/nemotron-3-super"), 90);

        match prev_t {
            Some(v) => std::env::set_var("THINKING_MODEL_CHUNK_TIMEOUT_SECS", v),
            None => std::env::remove_var("THINKING_MODEL_CHUNK_TIMEOUT_SECS"),
        }
        match prev_c {
            Some(v) => std::env::set_var("CHUNK_TIMEOUT_SECS", v),
            None => std::env::remove_var("CHUNK_TIMEOUT_SECS"),
        }
    }
}

#[cfg(test)]
mod transport_error_tests {
    use super::{classify_transport_error, MAX_TRANSPORT_RETRIES, TRANSPORT_BASE_DELAY_MS};

    #[test]
    fn transport_constants_are_reasonable() {
        // MAX_TRANSPORT_RETRIES should be small (transport errors are often persistent
        // infrastructure issues — burning many retries wastes time).
        assert!(
            MAX_TRANSPORT_RETRIES >= 2 && MAX_TRANSPORT_RETRIES <= 5,
            "MAX_TRANSPORT_RETRIES={MAX_TRANSPORT_RETRIES} must be in 2..=5"
        );
        // Base delay should be shorter than HTTP retries (upstream never received the
        // request so there is no backpressure signal to respect).
        assert!(
            TRANSPORT_BASE_DELAY_MS >= 500 && TRANSPORT_BASE_DELAY_MS <= 5000,
            "TRANSPORT_BASE_DELAY_MS={TRANSPORT_BASE_DELAY_MS} must be in 500..=5000"
        );
    }

    #[test]
    fn classify_builder_error() {
        // reqwest transport errors are opaque — we cannot construct a connect error
        // without a real network call. Here we verify classify_transport_error returns
        // "builder" for a URL-parse error (reqwest 0.12+ reports is_builder() = true).
        let err = reqwest::Client::builder()
            .build()
            .unwrap()
            .get("http://[::ffff:999.999.999.999]:1")
            .build()
            .unwrap_err();
        let kind = classify_transport_error(&err);
        assert_eq!(kind, "builder", "URL-parse error should classify as 'builder'");
    }
}

#[cfg(test)]
mod first_byte_retry_policy_tests {
    use super::{first_byte_retry_delay_ms, MAX_FIRST_BYTE_RETRIES};

    #[test]
    fn backoff_is_monotonic_and_bounded() {
        let delays: Vec<u64> = (0..).map_while(first_byte_retry_delay_ms).collect();
        assert_eq!(delays.len() as u32, MAX_FIRST_BYTE_RETRIES, "exactly the bounded budget");
        assert!(delays.windows(2).all(|w| w[0] <= w[1]), "monotonic non-decreasing backoff");
        assert!(delays.iter().all(|d| *d > 0), "every retry waits");
        assert!(delays.iter().all(|d| *d <= super::FIRST_BYTE_RETRY_MAX_DELAY_MS), "capped");
    }

    #[test]
    fn policy_terminates_after_bounded_retries() {
        let mut stalls = 0u32;
        let mut total_ms = 0u64;
        while let Some(delay) = first_byte_retry_delay_ms(stalls) {
            total_ms += delay;
            stalls += 1;
            assert!(stalls <= 100, "policy must terminate");
        }
        assert_eq!(stalls, MAX_FIRST_BYTE_RETRIES, "no infinite retry loop");
        assert!(
            total_ms <= MAX_FIRST_BYTE_RETRIES as u64 * super::FIRST_BYTE_RETRY_MAX_DELAY_MS,
            "total backoff is bounded"
        );
    }

    #[test]
    fn exhausted_budget_is_terminal() {
        assert!(first_byte_retry_delay_ms(MAX_FIRST_BYTE_RETRIES).is_none());
        assert!(first_byte_retry_delay_ms(u32::MAX).is_none(), "no shift overflow at extremes");
    }
}

/// COR-30: the retry loop itself, not just the classifier. These drive the real
/// `resilient_send`/`resilient_send_raw` against a wiremock upstream and count the
/// HTTP requests that actually arrived, so a regression that re-enters the backoff
/// loop for a permanent 404/410 fails here regardless of timing.
///
/// A 404/410 case finishes in ONE round-trip (that is the fix), so it costs no
/// backoff time. The 5xx/429 cases keep their existing budgets (already bounded);
/// their backoff is short enough for a test. Attempt bounds come from the loop's
/// own counters, and `cor30_retry_policy_is_bounded_by_attempts_not_time` proves
/// the policy terminates from the counters alone.
#[cfg(test)]
mod cor30_permanent_error_tests {
    use std::sync::Arc;

    use wiremock::matchers::{method, path};
    use wiremock::{Mock, MockServer, ResponseTemplate};

    use super::{resilient_send, resilient_send_raw};
    use crate::models::openai::OpenAIRequest;
    use crate::proxy::classify::{classify_error, delay_with_jitter, ErrorClass};
    use crate::proxy::concurrency::CircuitBreakerMap;

    fn req(model: &str) -> OpenAIRequest {
        OpenAIRequest {
            model: model.to_string(),
            messages: vec![],
            max_tokens: Some(64),
            temperature: None,
            top_p: None,
            stop: None,
            stream: None,
            stream_options: None,
            tools: None,
            tool_choice: None,
            parallel_tool_calls: None,
            chat_template_kwargs: None,
            reasoning_effort: None,
            thinking: None,
            response_format: None,
            top_k: None,
            metadata: None,
            context_management: None,
        }
    }

    fn config(base_url: &str) -> crate::config::Config {
        let mut config = crate::config::Config::minimal_for_tests();
        config.upstreams.insert(
            "default".to_string(),
            crate::config::UpstreamConfig {
                base_url: base_url.to_string(),
                api_key: None,
                upstream_type: None,
            },
        );
        config
    }

    fn headers() -> crate::proxy::headers::ClientHeaders {
        crate::proxy::headers::ClientHeaders::from_headers(&axum::http::HeaderMap::new())
    }

    fn breaker() -> crate::proxy::concurrency::CircuitBreaker {
        Arc::new(CircuitBreakerMap::new(false, 10, 60))
    }

    /// Run with FALLBACK_MODELS set (or unset). Serialized on TEST_ENV_MUTEX because
    /// the env var is process-global.
    async fn with_fallbacks<F, Fut>(value: Option<&str>, f: F)
    where
        F: FnOnce() -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let _guard =
            crate::proxy::TEST_ENV_MUTEX.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        let prev = std::env::var("FALLBACK_MODELS").ok();
        match value {
            Some(v) => std::env::set_var("FALLBACK_MODELS", v),
            None => std::env::remove_var("FALLBACK_MODELS"),
        }
        f().await;
        match prev {
            Some(p) => std::env::set_var("FALLBACK_MODELS", p),
            None => std::env::remove_var("FALLBACK_MODELS"),
        }
    }

    /// Mount a mock that always answers `status` with `body`, then run `send`.
    async fn run_case<F, Fut>(
        status: u16,
        body: &str,
        fallbacks: Option<&str>,
        send: F,
    ) -> MockServer
    where
        F: FnOnce(crate::config::Config) -> Fut,
        Fut: std::future::Future<Output = ()>,
    {
        let server = MockServer::start().await;
        Mock::given(method("POST"))
            .and(path("/v1/chat/completions"))
            .respond_with(
                ResponseTemplate::new(status)
                    .set_body_string(body)
                    .insert_header("content-type", "application/json"),
            )
            .mount(&server)
            .await;

        let config = config(&server.uri());
        with_fallbacks(fallbacks, || send(config)).await;
        server
    }

    /// Requests the upstream actually received.
    async fn received(server: &MockServer) -> usize {
        server.received_requests().await.map(|r| r.len()).unwrap_or(0)
    }

    #[tokio::test]
    async fn cor30_404_fails_fast_without_retrying() {
        let server = run_case(404, "404 page not found", None, |config| async move {
            let mut r = req("gone-model");
            let err = resilient_send(
                &reqwest::Client::new(),
                &config,
                &mut r,
                "default",
                &breaker(),
                &headers(),
            )
            .await
            .expect_err("404 must fail");
            assert!(err.to_string().contains("Fatal"), "got: {err}");
        })
        .await;
        assert_eq!(received(&server).await, 1, "a 404 must never be retried on the same target");
    }

    #[tokio::test]
    async fn cor30_410_fails_fast_without_retrying() {
        let server = run_case(410, "410 Gone: model retired", None, |config| async move {
            let mut r = req("retired-model");
            let err = resilient_send(
                &reqwest::Client::new(),
                &config,
                &mut r,
                "default",
                &breaker(),
                &headers(),
            )
            .await
            .expect_err("410 must fail");
            assert!(err.to_string().contains("Fatal"), "got: {err}");
        })
        .await;
        assert_eq!(received(&server).await, 1, "a 410 must never be retried on the same target");
    }

    #[tokio::test]
    async fn cor30_404_with_retryable_wording_is_not_retried() {
        // The exact regression: a body with retryable wording used to put the 404
        // back into the backoff loop.
        let server =
            run_case(404, "model temporarily unavailable, try again", None, |config| async move {
                let mut r = req("gone-model");
                let _ = resilient_send(
                    &reqwest::Client::new(),
                    &config,
                    &mut r,
                    "default",
                    &breaker(),
                    &headers(),
                )
                .await
                .expect_err("404 must fail");
            })
            .await;
        assert_eq!(received(&server).await, 1, "a 404 with retryable wording is still permanent");
    }

    #[tokio::test]
    async fn cor30_404_skips_to_the_fallback_exactly_once() {
        let server =
            run_case(404, "404 page not found", Some("healthy-fallback"), |config| async move {
                let mut r = req("gone-model");
                let _ = resilient_send(
                    &reqwest::Client::new(),
                    &config,
                    &mut r,
                    "default",
                    &breaker(),
                    &headers(),
                )
                .await
                .expect_err("the fallback also 404s here");
                assert_eq!(r.model, "healthy-fallback", "the request moved to the fallback target");
            })
            .await;
        // primary (404) -> the single configured fallback (404) -> Fatal.
        // No retry of either target, and no second jump (none configured).
        assert_eq!(received(&server).await, 2, "404 must make exactly ONE fallback jump");
    }

    #[tokio::test]
    async fn cor30_streaming_404_is_not_retried() {
        let server = run_case(404, "404 page not found", None, |config| async move {
            let mut r = req("gone-model");
            let _ = resilient_send_raw(
                &reqwest::Client::new(),
                &config,
                &mut r,
                "default",
                &breaker(),
                &headers(),
            )
            .await
            .expect_err("404 must fail");
        })
        .await;
        assert_eq!(received(&server).await, 1, "the streaming path must fail fast on 404 too");
    }

    #[tokio::test]
    async fn cor30_500_still_retries_the_same_target() {
        let server = run_case(500, "internal server error", None, |config| async move {
            let mut r = req("flaky-model");
            let _ = resilient_send(
                &reqwest::Client::new(),
                &config,
                &mut r,
                "default",
                &breaker(),
                &headers(),
            )
            .await
            .expect_err("500 exhausts its budget");
        })
        .await;
        assert_eq!(received(&server).await, 3, "500 keeps its 3-attempt retry budget");
    }

    #[tokio::test]
    async fn cor30_429_still_retries_the_same_target() {
        let server = run_case(429, "plain rate limit message", None, |config| async move {
            let mut r = req("busy-model");
            let err = resilient_send(
                &reqwest::Client::new(),
                &config,
                &mut r,
                "default",
                &breaker(),
                &headers(),
            )
            .await
            .expect_err("429 exhausts its budget");
            // The Retryable exhaustion path, NOT the Fatal one: 429 keeps its
            // retry semantics (max_retries=1 means one attempt in the loop's
            // off-by-one accounting, unchanged by COR-30).
            assert!(err.to_string().contains("after 1 retries"), "got: {err}");
            assert!(!err.to_string().contains("Fatal"), "429 must never become Fatal");
        })
        .await;
        assert_eq!(received(&server).await, 1, "429 budget is bounded (1 attempt)");
    }

    #[tokio::test]
    async fn cor30_429_with_not_found_body_stays_retryable() {
        // Existing invariant (M5-style guard): the status wins on 429 even when the
        // body says "not found". COR-30 must not narrow this to a Fatal.
        let server = run_case(429, "service not found in registry", None, |config| async move {
            let mut r = req("busy-model");
            let err = resilient_send(
                &reqwest::Client::new(),
                &config,
                &mut r,
                "default",
                &breaker(),
                &headers(),
            )
            .await
            .expect_err("429 exhausts its budget");
            assert!(!err.to_string().contains("Fatal"), "429 + 'not found' must stay Retryable");
        })
        .await;
        assert_eq!(received(&server).await, 1, "bounded: the status guard still applies");
    }

    /// COR-30: the attempt count is bounded by the classifiers' own budgets, not
    /// by elapsed time. Drive the exact decision the retry loop makes (classify ->
    /// retry while `attempt < max_retries`, else stop) with a REAL error body and
    /// count iterations; no sleeps, no clock.
    #[test]
    fn cor30_retry_policy_is_bounded_by_attempts_not_time() {
        fn attempts_until_terminal(status: u16, body: &str) -> u32 {
            let upstream = crate::proxy::error_types::parse_upstream_error(status, body);
            let class = classify_error(&upstream);
            let mut attempt = 0u32;
            loop {
                attempt += 1;
                match class {
                    // Mirrors retry.rs: `if attempt >= max_retries { give up }`.
                    ErrorClass::Retryable { max_retries, .. } if attempt < max_retries => {}
                    _ => return attempt,
                }
            }
        }

        // Permanent statuses terminate on the first attempt, whatever the body says.
        assert_eq!(attempts_until_terminal(404, "404 page not found"), 1);
        assert_eq!(attempts_until_terminal(404, "model temporarily unavailable"), 1);
        assert_eq!(attempts_until_terminal(410, "410 Gone: model retired"), 1);

        // Transient statuses keep their bounded budgets (503 has the largest).
        assert!(attempts_until_terminal(500, "internal error") >= 2);
        assert!(attempts_until_terminal(503, "service unavailable") >= 2);
        assert!(attempts_until_terminal(429, "rate limited") >= 1);
        // 503 is the longest budget in classify_by_status; nothing exceeds it.
        let worst = attempts_until_terminal(503, "service unavailable");
        for (status, body) in [(500u16, "boom"), (502, "bad gateway"), (529, "overloaded")] {
            assert!(attempts_until_terminal(status, body) <= worst);
        }

        // The backoff for the bounded budget is finite too: it grows, caps, and stops.
        // (Sleeps happen only on attempts 1..worst, never on the terminal attempt.)
        let total: u64 = (1..worst).map(|attempt| delay_with_jitter(5000, attempt)).sum();
        assert!(total < 120_000, "bounded backoff, not a ~3 minute permanent retry");
    }
}

#[cfg(test)]
mod per_model_cb_tests {
    use crate::circuit_breaker::CircuitState;
    use crate::proxy::concurrency::CircuitBreakerMap;

    #[tokio::test]
    async fn disabled_registry_always_allows() {
        let map = CircuitBreakerMap::new(false, 10, 60);
        let cb = map.get("model-a").await;
        let (allowed, _gen) = cb.is_allowed().await;
        assert!(allowed, "disabled CB must always allow");
    }

    #[tokio::test]
    async fn different_models_get_independent_breakers() {
        let map = CircuitBreakerMap::new(true, 2, 60);

        // Trip model-a's breaker
        let cb_a = map.get("model-a").await;
        let (_, gen) = cb_a.is_allowed().await;
        cb_a.record_failure(gen).await;
        let (_, gen) = cb_a.is_allowed().await;
        cb_a.record_failure(gen).await;
        assert_eq!(cb_a.state().await, CircuitState::Open, "model-a should be open");

        // model-b must still be closed (independent breaker)
        let cb_b = map.get("model-b").await;
        let (allowed, _) = cb_b.is_allowed().await;
        assert!(allowed, "model-b must still be allowed when model-a is open");
        assert_eq!(cb_b.state().await, CircuitState::Closed);
    }

    #[tokio::test]
    async fn same_model_returns_same_breaker() {
        let map = CircuitBreakerMap::new(true, 5, 60);
        let cb1 = map.get("model-x").await;
        let cb2 = map.get("model-x").await;
        // Both should point to the same Arc (same underlying breaker)
        assert!(std::sync::Arc::ptr_eq(&cb1, &cb2), "same model must return same breaker instance");
    }

    #[tokio::test]
    async fn success_resets_per_model_breaker() {
        let map = CircuitBreakerMap::new(true, 2, 60);
        let cb = map.get("model-c").await;

        // Record one failure
        let (_, gen) = cb.is_allowed().await;
        cb.record_failure(gen).await;
        assert_eq!(cb.state().await, CircuitState::Closed, "one failure must not open");

        // Record success — should reset counter
        let (_, gen) = cb.is_allowed().await;
        cb.record_success(gen).await;

        // Now another failure should not open (counter was reset)
        let (_, gen) = cb.is_allowed().await;
        cb.record_failure(gen).await;
        assert_eq!(
            cb.state().await,
            CircuitState::Closed,
            "counter should have been reset by success"
        );
    }
}
