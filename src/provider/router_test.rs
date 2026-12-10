//! Router policy tests: ordering, target parsing, headers and failure decisions.

use crate::provider::router::*;
use crate::provider::TargetKey;
use crate::proxy::classify::{ErrorClass, MAX_RETRIES};

fn runtime(name: &str, model: &str, order: u32) -> TargetRuntime {
    TargetRuntime::new(TargetSpec::new(TargetKey::new(name, model), order))
}

fn names(ordered: &[TargetRuntime]) -> Vec<&str> {
    ordered.iter().map(|target| target.spec.key.upstream.as_str()).collect()
}

#[test]
fn order_is_health_then_cost_then_latency_then_weight_then_declaration() {
    let mut cheap_but_slow = runtime("slow", "m", 0);
    cheap_but_slow.spec.cost_rank = 1;
    cheap_but_slow.latency_ms = Some(900);

    let mut cheap_and_fast = runtime("fast", "m", 1);
    cheap_and_fast.spec.cost_rank = 0;
    cheap_and_fast.latency_ms = Some(100);

    let mut degraded = runtime("degraded", "m", 2);
    degraded.health = HealthState::Degraded;
    degraded.spec.cost_rank = 0;
    degraded.latency_ms = Some(1);

    let mut open = runtime("open", "m", 3);
    open.health = HealthState::Open;

    let ordered = order_targets(&[open, degraded, cheap_but_slow, cheap_and_fast]);
    assert_eq!(names(&ordered), vec!["fast", "slow", "degraded", "open"]);
}

#[test]
fn unknown_latency_sorts_after_measured_latency() {
    let measured = {
        let mut target = runtime("measured", "m", 1);
        target.latency_ms = Some(5_000);
        target
    };
    let unmeasured = runtime("unmeasured", "m", 0);
    assert_eq!(names(&order_targets(&[unmeasured, measured])), vec!["measured", "unmeasured"]);
}

#[test]
fn equal_targets_keep_configuration_order() {
    let targets = vec![runtime("b", "m", 1), runtime("a", "m", 0), runtime("c", "m", 2)];
    assert_eq!(names(&order_targets(&targets)), vec!["a", "b", "c"]);
}

#[test]
fn weight_breaks_ties_before_declaration_order() {
    let mut heavy = runtime("heavy", "m", 5);
    heavy.spec.weight = 500;
    let light = runtime("light", "m", 0);
    assert_eq!(names(&order_targets(&[light, heavy])), vec!["heavy", "light"]);
}

#[test]
fn open_targets_are_last_but_never_dropped() {
    // A half-open probe may still be admitted, so Open is reordered, not removed.
    let mut open = runtime("open", "m", 0);
    open.health = HealthState::Open;
    let ordered = order_targets(&[open, runtime("ok", "m", 1)]);
    assert_eq!(ordered.len(), 2);
    assert_eq!(names(&ordered), vec!["ok", "open"]);
}

#[test]
fn parse_target_list_keeps_model_colons_and_skips_malformed_entries() {
    let parsed = parse_target_list(" a:m1 , b:vendor/m2:free,no-colon,c:, ,, d:m3 ");
    assert_eq!(
        parsed,
        vec![
            TargetKey::new("a", "m1"),
            TargetKey::new("b", "vendor/m2:free"),
            TargetKey::new("d", "m3"),
        ]
    );
    assert!(parse_target_list("").is_empty());
}

#[test]
fn permit_keys_are_per_upstream_and_model() {
    let a = TargetKey::new("upstream-a", "same-model");
    let b = TargetKey::new("upstream-b", "same-model");
    assert_ne!(a.permit_key(), b.permit_key());
    assert_eq!(a.permit_key(), "upstream-a:same-model");
    assert_eq!(a.to_string(), "upstream-a:same-model");
}

fn retryable(max_retries: u32) -> ErrorClass {
    ErrorClass::Retryable { base_delay_ms: 1000, max_retries, reason: "test" }
}

#[test]
fn transient_errors_retry_the_same_target_first() {
    // 429 is not fallback-eligible: retry the same target before moving on.
    assert_eq!(
        decide_after_failure(429, &retryable(3), 1, true),
        RouteAction::RetrySameTarget { base_delay_ms: 1000 }
    );
}

#[test]
fn exhausted_transient_errors_move_to_the_next_target() {
    assert_eq!(decide_after_failure(429, &retryable(3), 3, true), RouteAction::TryNextTarget);
    assert_eq!(decide_after_failure(429, &retryable(3), 3, false), RouteAction::GiveUp);
}

#[test]
fn availability_errors_jump_to_the_next_target_immediately() {
    // 503 is fallback-eligible: no point burning the retry budget on a dead target.
    assert_eq!(decide_after_failure(503, &retryable(3), 1, true), RouteAction::TryNextTarget);
    // With no next target, fall back to normal retry behavior.
    assert_eq!(
        decide_after_failure(503, &retryable(3), 1, false),
        RouteAction::RetrySameTarget { base_delay_ms: 1000 }
    );
}

#[test]
fn fatal_errors_never_fall_back_except_for_availability_statuses() {
    let fatal = ErrorClass::Fatal { reason: "test" };
    assert_eq!(decide_after_failure(401, &fatal, 1, true), RouteAction::GiveUp);
    assert_eq!(decide_after_failure(400, &fatal, 1, true), RouteAction::GiveUp);
    assert_eq!(decide_after_failure(404, &fatal, 1, true), RouteAction::TryNextTarget);
    assert_eq!(decide_after_failure(410, &fatal, 1, true), RouteAction::TryNextTarget);
}

#[test]
fn fixable_errors_retry_to_clamp_then_give_up_without_fallback() {
    let fixable = ErrorClass::Fixable { reason: "test" };
    assert_eq!(
        decide_after_failure(400, &fixable, 1, true),
        RouteAction::RetrySameTarget { base_delay_ms: 0 }
    );
    assert_eq!(decide_after_failure(400, &fixable, MAX_RETRIES, true), RouteAction::GiveUp);
}

#[test]
fn open_breaker_skips_to_the_next_target() {
    assert_eq!(decide_on_open_breaker(true), RouteAction::TryNextTarget);
    assert_eq!(decide_on_open_breaker(false), RouteAction::GiveUp);
}
