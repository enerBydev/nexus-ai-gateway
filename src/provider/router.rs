//! COR-07 multi-target router (skeleton).
//!
//! The provider trait owns the dialect; this module owns the policy: which target to
//! try, in which order, and what to do after a failure. Everything here is pure and
//! deterministic so the eventual async executor is thin and the decisions are testable
//! without a network.
//!
//! Not implemented yet (depends on other fronts):
//! - per-upstream rate limiting (only per-model semaphores exist today),
//! - reading an ordered target list from configuration (today `MODEL_MAP` is 1:1),
//! - the async execution loop that ties permits + breakers + providers together.

use std::fmt;

use axum::http::{HeaderMap, HeaderValue};

use super::TargetKey;
use crate::proxy::classify::ErrorClass;
use crate::proxy::retry::is_fallback_eligible_status;

// ═══════════════════════════════════════════════════════════════════════════════
// Targets
// ═══════════════════════════════════════════════════════════════════════════════

/// Static routing preferences of one target. Health and latency are runtime.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub struct TargetSpec {
    pub key: TargetKey,
    /// Relative share when targets are otherwise equal (higher = more traffic).
    pub weight: u32,
    /// Lower is cheaper. `0` when unknown.
    pub cost_rank: u32,
    /// Position in configuration, the final deterministic tie-break.
    pub order: u32,
}

#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
impl TargetSpec {
    pub fn new(key: TargetKey, order: u32) -> Self {
        Self { key, weight: 100, cost_rank: 0, order }
    }

    pub fn with_weight(mut self, weight: u32) -> Self {
        self.weight = weight;
        self
    }

    pub fn with_cost_rank(mut self, cost_rank: u32) -> Self {
        self.cost_rank = cost_rank;
        self
    }
}

/// Per-target health at routing time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub enum HealthState {
    /// Circuit closed (or disabled) and last probes succeeded.
    Healthy,
    /// Recent failures but the breaker still admits requests.
    Degraded,
    /// Circuit open: only a half-open probe should be admitted.
    Open,
}

#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
impl HealthState {
    fn rank(self) -> u8 {
        match self {
            HealthState::Healthy => 0,
            HealthState::Degraded => 1,
            HealthState::Open => 2,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            HealthState::Healthy => "healthy",
            HealthState::Degraded => "degraded",
            HealthState::Open => "open",
        }
    }
}

/// A target plus its live signals.
#[derive(Debug, Clone)]
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub struct TargetRuntime {
    pub spec: TargetSpec,
    pub health: HealthState,
    /// EWMA of successful request latency, milliseconds. `None` = never measured,
    /// which sorts after every measured value (an unknown is not a fast target).
    pub latency_ms: Option<u64>,
    /// Requests currently holding a permit for this target.
    pub in_flight: u32,
}

#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
impl TargetRuntime {
    pub fn new(spec: TargetSpec) -> Self {
        Self { spec, health: HealthState::Healthy, latency_ms: None, in_flight: 0 }
    }
}

/// Attempt order: health first (an open breaker goes last, not away: a half-open
/// probe may still be admitted), then cost, latency (unknown last), weight
/// (descending) and finally the configured order. Fully deterministic.
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub fn order_targets(targets: &[TargetRuntime]) -> Vec<TargetRuntime> {
    let mut ordered = targets.to_vec();
    ordered.sort_by(|a, b| {
        a.health
            .rank()
            .cmp(&b.health.rank())
            .then(a.spec.cost_rank.cmp(&b.spec.cost_rank))
            .then(match (a.latency_ms, b.latency_ms) {
                (Some(a), Some(b)) => a.cmp(&b),
                (Some(_), None) => std::cmp::Ordering::Less,
                (None, Some(_)) => std::cmp::Ordering::Greater,
                (None, None) => std::cmp::Ordering::Equal,
            })
            .then(b.spec.weight.cmp(&a.spec.weight))
            .then(a.spec.order.cmp(&b.spec.order))
    });
    ordered
}

/// Parse a proposed multi-target route value: `upstream:model,upstream:model`.
///
/// The model part is everything after the FIRST colon, so model ids containing
/// `:` survive (same rule as COR-05 for `MODEL_MAP`). Not read by `Config` yet.
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub fn parse_target_list(raw: &str) -> Vec<TargetKey> {
    raw.split(',')
        .filter_map(|entry| {
            let entry = entry.trim();
            if entry.is_empty() {
                return None;
            }
            let (upstream, model) = entry.split_once(':')?;
            let (upstream, model) = (upstream.trim(), model.trim());
            if upstream.is_empty() || model.is_empty() {
                return None;
            }
            Some(TargetKey::new(upstream, model))
        })
        .collect()
}

// ═══════════════════════════════════════════════════════════════════════════════
// Attempt headers
// ═══════════════════════════════════════════════════════════════════════════════

/// Response headers describing which target actually served the request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttemptHeaders {
    pub target: TargetKey,
    /// How many targets were skipped before this one succeeded (0 = primary).
    pub fallback_count: u32,
    /// Effort actually sent, after policy resolution.
    pub effort_effective: Option<String>,
}

impl AttemptHeaders {
    pub fn new(target: TargetKey) -> Self {
        Self { target, fallback_count: 0, effort_effective: None }
    }

    /// `x-nexus-target` is the named upstream; the model is already carried by
    /// `x-nexus-upstream-model` (Issue #75). Invalid header values are skipped,
    /// never panicked on.
    pub fn insert(&self, headers: &mut HeaderMap) {
        let mut insert = |name: &'static str, value: &str| {
            if let Ok(value) = HeaderValue::from_str(value) {
                headers.insert(name, value);
            }
        };
        insert("x-nexus-target", &self.target.upstream);
        insert("x-nexus-upstream-model", &self.target.model);
        insert("x-nexus-fallback-count", &self.fallback_count.to_string());
        if let Some(effort) = &self.effort_effective {
            insert("x-nexus-effort-effective", effort);
        }
    }
}

// ═══════════════════════════════════════════════════════════════════════════════
// Failure policy
// ═══════════════════════════════════════════════════════════════════════════════

/// What the executor should do after one failed attempt.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub enum RouteAction {
    /// Retry the same target after a backoff (jitter applied by the executor).
    RetrySameTarget { base_delay_ms: u64 },
    /// Give up on this target and try the next one in the order.
    TryNextTarget,
    /// No target can serve the request: return the error to the client.
    GiveUp,
}

#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
impl fmt::Display for RouteAction {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RouteAction::RetrySameTarget { base_delay_ms } => {
                write!(f, "retry-same-target({base_delay_ms}ms)")
            }
            RouteAction::TryNextTarget => f.write_str("try-next-target"),
            RouteAction::GiveUp => f.write_str("give-up"),
        }
    }
}

/// Decide after a failed attempt.
///
/// Mirrors today's `retry.rs` policy (one source of truth for the sketch):
/// - availability signals (5xx/404/410) jump to the next target when one exists,
/// - transient classes retry the same target until their own retry budget is spent,
/// - fixable classes retry to clamp/correct, then give up (a different target cannot
///   fix a malformed request),
/// - auth / bad-request / overflow never fall back: another target cannot fix them.
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub fn decide_after_failure(
    status: u16,
    class: &ErrorClass,
    attempt: u32,
    has_next_target: bool,
) -> RouteAction {
    if is_fallback_eligible_status(status) && has_next_target {
        return RouteAction::TryNextTarget;
    }
    match class {
        ErrorClass::Retryable { base_delay_ms, max_retries, .. } => {
            if attempt < *max_retries {
                RouteAction::RetrySameTarget { base_delay_ms: *base_delay_ms }
            } else if has_next_target {
                RouteAction::TryNextTarget
            } else {
                RouteAction::GiveUp
            }
        }
        ErrorClass::Fixable { .. } => {
            if attempt < crate::proxy::classify::MAX_RETRIES {
                RouteAction::RetrySameTarget { base_delay_ms: 0 }
            } else {
                RouteAction::GiveUp
            }
        }
        ErrorClass::Fatal { .. } => RouteAction::GiveUp,
    }
}

/// An open circuit breaker is an availability signal: skip to the next target.
#[allow(dead_code)] // Multi-target executor surface: MODEL_TARGETS is not read by Config yet.
pub fn decide_on_open_breaker(has_next_target: bool) -> RouteAction {
    if has_next_target {
        RouteAction::TryNextTarget
    } else {
        RouteAction::GiveUp
    }
}

#[cfg(test)]
#[path = "router_test.rs"]
mod router_test;
