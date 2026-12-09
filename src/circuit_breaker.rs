//! Circuit Breaker for upstream request protection
//!
//! Implements the circuit breaker pattern to prevent cascade failures
//! when the upstream API becomes unhealthy.

use std::sync::atomic::{AtomicU32, Ordering};
use std::time::{Duration, Instant};
use tokio::sync::RwLock;

/// Circuit breaker states
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum CircuitState {
    /// Normal operation - requests are allowed
    Closed,
    /// Failing fast - requests are rejected
    Open,
    /// Testing if upstream has recovered
    HalfOpen,
}

/// Circuit breaker for upstream requests
///
/// Tracks consecutive failures and opens the circuit when threshold is reached.
/// After recovery timeout, transitions to half-open to test if upstream recovered.
/// Uses CAS-based probe admission to guarantee only one probe at a time.
/// Uses generation counter to prevent stale in-flight completions from changing state.
pub struct CircuitBreaker {
    /// When false, the circuit breaker is a no-op (always allows, never records).
    enabled: bool,
    state: RwLock<CircuitState>,
    failure_count: AtomicU32,
    failure_threshold: u32,
    recovery_timeout: Duration,
    last_failure: RwLock<Option<Instant>>,
    /// Tracks how many probes have been admitted in current HalfOpen phase.
    /// CAS on this field ensures only one probe is admitted at a time.
    half_open_probes: AtomicU32,
    /// Generation counter incremented on each HalfOpen transition.
    /// Callers receive the generation when admitted and must present it
    /// when recording results, preventing stale in-flight completions.
    generation: AtomicU32,
    /// COR-20: how long a HalfOpen probe may stay in flight before its slot is
    /// reclaimed. A cancelled request or dropped stream never reports back, and
    /// without this the single probe slot would stay reserved forever.
    probe_timeout: Duration,
    /// COR-20: when the current HalfOpen probe was admitted.
    half_open_probe_started: std::sync::Mutex<Option<Instant>>,
    /// COR-20: serializes probe-slot reclamation so concurrent callers cannot both
    /// bump the generation (which would invalidate the probe they just admitted).
    probe_reset: tokio::sync::Mutex<()>,
}

/// COR-20: default cap on a HalfOpen probe's lifetime. Long enough for a slow
/// streaming request, short enough that a stuck probe cannot wedge the breaker.
pub const DEFAULT_PROBE_TIMEOUT: Duration = Duration::from_secs(300);

impl CircuitBreaker {
    pub fn new(failure_threshold: u32, recovery_timeout: Duration) -> Self {
        Self::new_with_probe_timeout(failure_threshold, recovery_timeout, DEFAULT_PROBE_TIMEOUT)
    }

    /// COR-20: explicit probe timeout, mainly for tests.
    pub fn new_with_probe_timeout(
        failure_threshold: u32,
        recovery_timeout: Duration,
        probe_timeout: Duration,
    ) -> Self {
        Self {
            enabled: true,
            state: RwLock::new(CircuitState::Closed),
            failure_count: AtomicU32::new(0),
            failure_threshold,
            recovery_timeout,
            last_failure: RwLock::new(None),
            half_open_probes: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            probe_timeout,
            half_open_probe_started: std::sync::Mutex::new(None),
            probe_reset: tokio::sync::Mutex::new(()),
        }
    }

    /// Create a disabled circuit breaker (no-op: always allows, never records).
    pub fn disabled() -> Self {
        Self {
            enabled: false,
            state: RwLock::new(CircuitState::Closed),
            failure_count: AtomicU32::new(0),
            failure_threshold: 0,
            recovery_timeout: Duration::from_secs(0),
            last_failure: RwLock::new(None),
            half_open_probes: AtomicU32::new(0),
            generation: AtomicU32::new(0),
            probe_timeout: Duration::from_secs(0),
            half_open_probe_started: std::sync::Mutex::new(None),
            probe_reset: tokio::sync::Mutex::new(()),
        }
    }

    /// COR-20: has the in-flight HalfOpen probe outlived `probe_timeout`?
    /// A missing timestamp while a probe is reserved is inconsistent state and is
    /// treated as expired (reclaiming is always safer than wedging).
    fn half_open_probe_expired(&self) -> bool {
        let started =
            *self.half_open_probe_started.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        match started {
            Some(at) => at.elapsed() >= self.probe_timeout,
            None => true,
        }
    }

    fn mark_probe_started(&self) {
        *self.half_open_probe_started.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some(Instant::now());
    }

    fn clear_probe_started(&self) {
        *self.half_open_probe_started.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) =
            None;
    }

    /// Check if requests should be allowed.
    /// Returns (allowed, generation) where generation must be passed
    /// to record_success/record_failure to prevent stale completions.
    pub async fn is_allowed(&self) -> (bool, u32) {
        if !self.enabled {
            return (true, 0);
        }
        let state = *self.state.read().await;
        match state {
            CircuitState::Closed => {
                let gen = self.generation.load(Ordering::SeqCst);
                (true, gen)
            }
            CircuitState::Open => {
                let last = self.last_failure.read().await;
                if let Some(instant) = *last {
                    if instant.elapsed() >= self.recovery_timeout {
                        // Atomically reserve the probe slot via CAS.
                        // This ensures only one caller gets through the transition.
                        if self
                            .half_open_probes
                            .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                            .is_err()
                        {
                            // Another thread already transitioned and reserved the probe
                            drop(last);
                            tracing::debug!(
                                "HalfOpen: probe already reserved by another thread during transition"
                            );
                            return (false, 0);
                        }
                        // Increment generation to invalidate stale in-flight completions
                        let new_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                        self.mark_probe_started();
                        drop(last);
                        *self.state.write().await = CircuitState::HalfOpen;
                        tracing::info!(
                            "Circuit breaker transitioning to HALF-OPEN (generation={})",
                            new_gen
                        );
                        return (true, new_gen);
                    }
                }
                (false, 0)
            }
            CircuitState::HalfOpen => {
                // CAS ensures only one probe is admitted at a time.
                // Unlike fetch_add, rejected callers don't increment the counter.
                if self
                    .half_open_probes
                    .compare_exchange(0, 1, Ordering::SeqCst, Ordering::SeqCst)
                    .is_ok()
                {
                    self.mark_probe_started();
                    let gen = self.generation.load(Ordering::SeqCst);
                    tracing::debug!("HalfOpen: allowing probe request (generation={})", gen);
                    (true, gen)
                } else if self.half_open_probe_expired() {
                    // COR-20: the in-flight probe never reported back (cancelled
                    // request, dropped stream). Serialize reclamation so exactly one
                    // caller wins; bump the generation so the stale probe's eventual
                    // completion is ignored, and hand the slot to a fresh probe.
                    let _reset = self.probe_reset.lock().await;
                    if self.half_open_probes.load(Ordering::SeqCst) == 1
                        && self.half_open_probe_expired()
                    {
                        let new_gen = self.generation.fetch_add(1, Ordering::SeqCst) + 1;
                        self.mark_probe_started();
                        tracing::warn!(
                            "HalfOpen probe timed out after {:?} — reclaiming slot for a fresh probe (generation={})",
                            self.probe_timeout,
                            new_gen
                        );
                        (true, new_gen)
                    } else {
                        (false, 0)
                    }
                } else {
                    tracing::debug!("HalfOpen: rejecting request (probe already in progress)");
                    (false, 0)
                }
            }
        }
    }

    /// Get current state
    #[allow(dead_code)]
    pub async fn state(&self) -> CircuitState {
        *self.state.read().await
    }

    /// Record a successful request.
    /// The generation parameter must match the current generation to prevent
    /// stale in-flight completions from closing the circuit.
    pub async fn record_success(&self, generation: u32) {
        if !self.enabled {
            return;
        }
        let current_state = *self.state.read().await;
        let current_gen = self.generation.load(Ordering::SeqCst);

        // Reject ALL stale completions regardless of current state.
        // A generation mismatch means the result is from a previous
        // HalfOpen phase — even if the circuit has since closed,
        // stale results must not mutate the breaker.
        if generation != current_gen {
            tracing::warn!(
                "Ignoring stale success (gen={}, current_gen={}) - result from previous generation",
                generation,
                current_gen
            );
            return;
        }

        match current_state {
            CircuitState::HalfOpen => {
                tracing::info!(
                    "Circuit breaker closing after successful probe (generation={})",
                    generation
                );
                self.failure_count.store(0, Ordering::SeqCst);
                self.half_open_probes.store(0, Ordering::SeqCst);
                self.clear_probe_started();
                *self.state.write().await = CircuitState::Closed;
            }
            CircuitState::Closed => {
                // Normal operation - just reset failure count
                self.failure_count.store(0, Ordering::SeqCst);
            }
            CircuitState::Open => {
                tracing::warn!("Received success while circuit is OPEN - ignoring stale result");
            }
        }
    }

    /// Record a failed request.
    /// The generation parameter must match the current generation to prevent
    /// stale in-flight completions from re-opening the circuit.
    pub async fn record_failure(&self, generation: u32) {
        if !self.enabled {
            return;
        }
        let current_gen = self.generation.load(Ordering::SeqCst);
        let current_state = *self.state.read().await;

        // Reject ALL stale completions regardless of current state.
        // A generation mismatch means the result is from a previous
        // HalfOpen phase — stale results must not mutate the breaker.
        if generation != current_gen {
            tracing::debug!(
                "Ignoring stale failure (gen={}, current_gen={}) - result from previous generation",
                generation,
                current_gen
            );
            return;
        }

        let count = self.failure_count.fetch_add(1, Ordering::SeqCst) + 1;
        *self.last_failure.write().await = Some(Instant::now());

        if current_state == CircuitState::HalfOpen {
            // Failed during half-open, go back to open
            self.half_open_probes.store(0, Ordering::SeqCst);
            self.clear_probe_started();
            *self.state.write().await = CircuitState::Open;
            tracing::warn!(
                "Circuit breaker back to OPEN after failure in half-open (generation={})",
                generation
            );
        } else if count >= self.failure_threshold {
            *self.state.write().await = CircuitState::Open;
            tracing::warn!(
                "Circuit breaker OPEN after {} consecutive failures (threshold={})",
                count,
                self.failure_threshold
            );
        }
    }
}

impl Default for CircuitBreaker {
    fn default() -> Self {
        // Issue #73: aligned with Config defaults (cb_threshold=10, cb_recovery_secs=60)
        // so the default is never silently out of sync with production behavior.
        Self::new(10, Duration::from_secs(60))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn test_circuit_breaker_starts_closed() {
        let cb = CircuitBreaker::default();
        let (allowed, _gen) = cb.is_allowed().await;
        assert!(allowed);
        assert_eq!(cb.state().await, CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_circuit_breaker_opens_after_threshold() {
        let cb = CircuitBreaker::new(2, Duration::from_secs(30));
        let (allowed, gen) = cb.is_allowed().await;
        assert!(allowed);
        cb.record_failure(gen).await;
        assert_eq!(cb.state().await, CircuitState::Closed);

        let (allowed, gen) = cb.is_allowed().await;
        assert!(allowed);
        cb.record_failure(gen).await;
        assert_eq!(cb.state().await, CircuitState::Open);

        let (allowed, _) = cb.is_allowed().await;
        assert!(!allowed);
    }

    #[tokio::test]
    async fn test_circuit_breaker_resets_on_success() {
        let cb = CircuitBreaker::new(2, Duration::from_secs(30));
        let (allowed, gen) = cb.is_allowed().await;
        assert!(allowed);
        cb.record_failure(gen).await;

        let (allowed, gen) = cb.is_allowed().await;
        assert!(allowed);
        cb.record_success(gen).await;
        assert_eq!(cb.state().await, CircuitState::Closed);

        let (allowed, _) = cb.is_allowed().await;
        assert!(allowed);
    }

    #[tokio::test]
    async fn test_stale_success_ignored() {
        let cb = CircuitBreaker::new(2, Duration::from_millis(0));

        // Get admission with generation 0
        let (allowed, old_gen) = cb.is_allowed().await;
        assert!(allowed);
        assert_eq!(old_gen, 0);

        // Open the circuit
        cb.record_failure(old_gen).await;
        cb.record_failure(old_gen).await;
        assert_eq!(cb.state().await, CircuitState::Open);

        // Move to half-open, which advances the generation.
        // Recovery timeout is 0ms so the transition is immediate.
        let (allowed, new_gen) = cb.is_allowed().await;
        assert!(allowed);
        assert_eq!(new_gen, 1);
        assert_eq!(cb.state().await, CircuitState::HalfOpen);

        // A stale success with old generation should be ignored.
        cb.record_success(old_gen).await;
        assert_eq!(cb.state().await, CircuitState::HalfOpen);

        // A current-generation success should close the circuit.
        cb.record_success(new_gen).await;
        assert_eq!(cb.state().await, CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_half_open_probe_timeout_reclaims_slot() {
        // Recovery 0 -> Open transitions to HalfOpen immediately; probe budget 20ms.
        let cb = CircuitBreaker::new_with_probe_timeout(
            1,
            Duration::from_millis(0),
            Duration::from_millis(20),
        );

        // Trip to Open.
        let (allowed, gen) = cb.is_allowed().await;
        assert!(allowed);
        cb.record_failure(gen).await;
        assert_eq!(cb.state().await, CircuitState::Open);

        // First probe admitted; while it is in flight nobody else gets in.
        let (allowed, probe_gen) = cb.is_allowed().await;
        assert!(allowed);
        assert_eq!(cb.state().await, CircuitState::HalfOpen);
        assert!(!cb.is_allowed().await.0, "only one probe at a time");

        // The probe never reports back (cancelled request / dropped stream).
        tokio::time::sleep(Duration::from_millis(50)).await;

        // A fresh probe is admitted with a NEW generation.
        let (allowed, fresh_gen) = cb.is_allowed().await;
        assert!(allowed, "an expired probe must not wedge the breaker");
        assert_ne!(fresh_gen, probe_gen, "stale probe generation must be invalidated");

        // The stale completion is ignored...
        cb.record_success(probe_gen).await;
        assert_eq!(cb.state().await, CircuitState::HalfOpen);
        // ...while the fresh one closes the circuit.
        cb.record_success(fresh_gen).await;
        assert_eq!(cb.state().await, CircuitState::Closed);
    }

    #[tokio::test]
    async fn test_half_open_probe_within_timeout_stays_exclusive() {
        let cb = CircuitBreaker::new_with_probe_timeout(
            1,
            Duration::from_millis(0),
            Duration::from_secs(60),
        );
        let (_, gen) = cb.is_allowed().await;
        cb.record_failure(gen).await;

        assert!(cb.is_allowed().await.0, "first probe admitted");
        assert!(!cb.is_allowed().await.0, "second request rejected inside the probe budget");
    }

    #[tokio::test]
    async fn test_failed_probe_returns_to_open_and_resets_slot() {
        let cb = CircuitBreaker::new_with_probe_timeout(
            1,
            Duration::from_millis(0),
            Duration::from_secs(60),
        );
        let (_, gen) = cb.is_allowed().await;
        cb.record_failure(gen).await;

        let (allowed, probe_gen) = cb.is_allowed().await;
        assert!(allowed);
        cb.record_failure(probe_gen).await;
        assert_eq!(cb.state().await, CircuitState::Open);

        // The slot was freed: the next call can probe again (recovery is 0ms).
        let (allowed, new_gen) = cb.is_allowed().await;
        assert!(allowed);
        assert_ne!(new_gen, probe_gen);
    }
}
