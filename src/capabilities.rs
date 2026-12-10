//! Per provider+model capability registry (COR-24).
//!
//! Claude Code shows the context window, max output and price of the *Claude*
//! model it believes it is talking to. When the request is routed to a NIM (or
//! any other) upstream those numbers are wrong. This module keeps a small
//! registry keyed by `(provider, model)` and resolves the effective values.
//!
//! Honesty rules:
//! - Every entry states how it was obtained. Catalog values are `Unverified`
//!   until a live probe confirms them.
//! - An unverified catalog value may only *tighten* a safe default, never
//!   widen it: a guess must not let more context through than the default.
//! - Pricing, when present, is catalog data (`x-nexus-catalog-*` headers), not
//!   an invoice. No price is invented for a model that has none.
//! - Nothing here copies Claude numbers onto a NIM model.

use crate::config::UpstreamType;

/// How a capability value was obtained.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Verification {
    /// Confirmed against a live upstream response.
    Verified,
    /// From a vendor catalog/documentation: plausible but NOT confirmed live.
    Unverified,
}

impl Verification {
    pub fn as_str(self) -> &'static str {
        match self {
            Verification::Verified => "verified",
            Verification::Unverified => "unverified",
        }
    }

    pub fn is_verified(self) -> bool {
        matches!(self, Verification::Verified)
    }
}

/// Catalog pricing in USD per million tokens. Never billing truth on its own.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Pricing {
    pub input_usd_per_mtok: f64,
    pub output_usd_per_mtok: f64,
}

/// What a registry entry knows about one model. `None` means "unknown", which
/// is different from zero: callers must not invent a value.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ModelCapabilities {
    pub context_window: Option<u32>,
    pub max_output_tokens: Option<u32>,
    pub pricing: Option<Pricing>,
    pub verification: Verification,
}

/// One registry row: capabilities belong to a (provider, model) pair, so the
/// same upstream model id can have different limits on two providers.
#[derive(Debug, Clone, Copy)]
pub struct CapabilityEntry {
    pub provider: UpstreamType,
    pub model: &'static str,
    pub capabilities: ModelCapabilities,
}

/// Built-in registry. Deliberately small: an entry is added only with a stated
/// provenance, and stays `Unverified` until a live upstream confirms it.
pub const REGISTRY: &[CapabilityEntry] = &[
    // NIM catalog candidate: 1M context / 65,536 output. Linked to this model because
    // it is the only NIM target with a catalogued effort range (none/medium/high), but
    // the association itself has NOT been probed: no price is recorded and nothing is
    // copied as an operational fact until a live probe promotes it to Verified.
    CapabilityEntry {
        provider: UpstreamType::NIM,
        model: "nvidia/nemotron-3-ultra-550b-a55b",
        capabilities: ModelCapabilities {
            context_window: Some(1_000_000),
            max_output_tokens: Some(65_536),
            pricing: None,
            verification: Verification::Unverified,
        },
    },
];

/// Where the effective upstream context limit came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ContextSource {
    /// `MODEL_LIMIT_OVERRIDES` (operator pin).
    Override,
    /// Capability registry.
    Catalog,
    /// Dynamic probe / cache.
    Probed,
    /// `PROBE_FALLBACK_CONTEXT_LIMIT` or the built-in fallback.
    Fallback,
}

impl ContextSource {
    pub fn as_str(self) -> &'static str {
        match self {
            ContextSource::Override => "override",
            ContextSource::Catalog => "catalog",
            ContextSource::Probed => "probed",
            ContextSource::Fallback => "fallback",
        }
    }
}

/// Resolved context limit plus its provenance.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct EffectiveCapabilities {
    pub context_window: u32,
    pub context_source: ContextSource,
    pub max_output_tokens: Option<u32>,
    pub pricing: Option<Pricing>,
    pub verification: Verification,
}

impl EffectiveCapabilities {
    /// Limit actually safe to use for request pre-checks.
    ///
    /// Overrides are operator intent and verified values are measured, so both
    /// are used as-is. An *unverified* catalog value may only tighten the safe
    /// default: a catalog guess must never widen what we let through.
    pub fn operational_context_window(&self, safe_default: u32) -> u32 {
        match self.context_source {
            ContextSource::Override => self.context_window,
            ContextSource::Catalog if self.verification.is_verified() => self.context_window,
            ContextSource::Catalog => self.context_window.min(safe_default),
            ContextSource::Probed | ContextSource::Fallback => self.context_window,
        }
    }
}

/// Resolve a `(provider, model)` entry from a registry slice (the built-in one in
/// production; a synthetic one in tests).
pub fn lookup_in(
    registry: &[CapabilityEntry],
    provider: UpstreamType,
    model: &str,
) -> Option<ModelCapabilities> {
    registry
        .iter()
        .find(|entry| entry.provider == provider && entry.model == model)
        .map(|entry| entry.capabilities)
}

/// Resolve a `(provider, model)` entry from the built-in registry.
pub fn lookup(provider: UpstreamType, model: &str) -> Option<ModelCapabilities> {
    lookup_in(REGISTRY, provider, model)
}

/// Resolve the effective context limit with precedence
/// `MODEL_LIMIT_OVERRIDES` > catalog > fallback.
pub fn resolve_context_in(
    registry: &[CapabilityEntry],
    provider: UpstreamType,
    model: &str,
    override_limit: Option<u32>,
    fallback: u32,
) -> EffectiveCapabilities {
    let catalog = lookup_in(registry, provider, model);

    if let Some(limit) = override_limit {
        return EffectiveCapabilities {
            context_window: limit,
            context_source: ContextSource::Override,
            max_output_tokens: catalog.and_then(|caps| caps.max_output_tokens),
            pricing: catalog.and_then(|caps| caps.pricing),
            verification: Verification::Verified,
        };
    }

    if let Some(caps) = catalog {
        if let Some(limit) = caps.context_window {
            return EffectiveCapabilities {
                context_window: limit,
                context_source: ContextSource::Catalog,
                max_output_tokens: caps.max_output_tokens,
                pricing: caps.pricing,
                verification: caps.verification,
            };
        }
    }

    EffectiveCapabilities {
        context_window: fallback,
        context_source: ContextSource::Fallback,
        max_output_tokens: catalog.and_then(|caps| caps.max_output_tokens),
        pricing: catalog.and_then(|caps| caps.pricing),
        verification: catalog.map(|caps| caps.verification).unwrap_or(Verification::Unverified),
    }
}

/// Resolve the effective context limit against the built-in registry.
pub fn resolve_context(
    provider: UpstreamType,
    model: &str,
    override_limit: Option<u32>,
    fallback: u32,
) -> EffectiveCapabilities {
    resolve_context_in(REGISTRY, provider, model, override_limit, fallback)
}

/// Effective values for one request, exposed as headers and metrics.
#[derive(Debug, Clone, PartialEq)]
pub struct CapabilityReport {
    pub provider: UpstreamType,
    pub upstream_name: String,
    pub model: String,
    pub context_limit: u32,
    pub context_source: ContextSource,
    pub cc_context_window: u32,
    pub max_output_tokens: Option<u32>,
    pub pricing: Option<Pricing>,
    pub verification: Verification,
}

impl CapabilityReport {
    pub fn resolve(
        provider: UpstreamType,
        upstream_name: &str,
        model: &str,
        context_limit: u32,
        cc_context_window: u32,
        context_source: ContextSource,
    ) -> Self {
        let catalog = lookup(provider, model);
        Self {
            provider,
            upstream_name: upstream_name.to_string(),
            model: model.to_string(),
            context_limit,
            context_source,
            cc_context_window,
            max_output_tokens: catalog.and_then(|caps| caps.max_output_tokens),
            pricing: catalog.and_then(|caps| caps.pricing),
            verification: catalog.map(|caps| caps.verification).unwrap_or(Verification::Unverified),
        }
    }

    /// Whether the effective context value is trustworthy: an operator pin or a
    /// live probe is authoritative even without catalog confirmation.
    pub fn context_is_verified(&self) -> bool {
        matches!(self.context_source, ContextSource::Override | ContextSource::Probed)
            || self.verification.is_verified()
    }

    /// Insert the effective-value headers into a response.
    ///
    /// `verified=false` means the context number is a catalog/fallback guess; the
    /// price headers are explicitly named `catalog` because they are not an invoice.
    pub fn insert_headers(&self, headers: &mut axum::http::HeaderMap) {
        let mut insert = |name: &'static str, value: String| {
            if let Ok(value) = axum::http::HeaderValue::from_str(&value) {
                headers.insert(name, value);
            }
        };
        insert("x-nexus-context-limit", self.context_limit.to_string());
        insert("x-nexus-context-source", self.context_source.as_str().to_string());
        insert("x-nexus-context-verified", self.context_is_verified().to_string());
        insert("x-nexus-cc-context-window", self.cc_context_window.to_string());
        if let Some(max_output) = self.max_output_tokens {
            insert("x-nexus-max-output", max_output.to_string());
        }
        if let Some(pricing) = self.pricing {
            insert(
                "x-nexus-catalog-input-price-usd-per-mtok",
                pricing.input_usd_per_mtok.to_string(),
            );
            insert(
                "x-nexus-catalog-output-price-usd-per-mtok",
                pricing.output_usd_per_mtok.to_string(),
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Synthetic registry: same model id on two providers with different values, one
    /// verified and one catalog-only.
    const TEST_REGISTRY: &[CapabilityEntry] = &[
        CapabilityEntry {
            provider: UpstreamType::NIM,
            model: "vendor/verified",
            capabilities: ModelCapabilities {
                context_window: Some(500_000),
                max_output_tokens: Some(16_000),
                pricing: Some(Pricing { input_usd_per_mtok: 0.5, output_usd_per_mtok: 1.5 }),
                verification: Verification::Verified,
            },
        },
        CapabilityEntry {
            provider: UpstreamType::NIM,
            model: "vendor/unverified",
            capabilities: ModelCapabilities {
                context_window: Some(1_000_000),
                max_output_tokens: None,
                pricing: None,
                verification: Verification::Unverified,
            },
        },
        CapabilityEntry {
            provider: UpstreamType::Anthropic,
            model: "vendor/verified",
            capabilities: ModelCapabilities {
                context_window: Some(200_000),
                max_output_tokens: Some(8_192),
                pricing: None,
                verification: Verification::Verified,
            },
        },
    ];

    #[test]
    fn lookup_is_provider_scoped() {
        let nim = lookup_in(TEST_REGISTRY, UpstreamType::NIM, "vendor/verified").unwrap();
        let anthropic =
            lookup_in(TEST_REGISTRY, UpstreamType::Anthropic, "vendor/verified").unwrap();
        assert_eq!(nim.context_window, Some(500_000));
        assert_eq!(anthropic.context_window, Some(200_000));
        assert_eq!(lookup_in(TEST_REGISTRY, UpstreamType::OpenAI, "vendor/verified"), None);
    }

    #[test]
    fn override_wins_over_catalog() {
        let resolved = resolve_context_in(
            TEST_REGISTRY,
            UpstreamType::NIM,
            "vendor/unverified",
            Some(123_456),
            200_000,
        );
        assert_eq!(resolved.context_window, 123_456);
        assert_eq!(resolved.context_source, ContextSource::Override);
        assert_eq!(resolved.operational_context_window(200_000), 123_456);
    }

    #[test]
    fn catalog_beats_fallback() {
        let resolved =
            resolve_context_in(TEST_REGISTRY, UpstreamType::NIM, "vendor/verified", None, 200_000);
        assert_eq!(resolved.context_window, 500_000);
        assert_eq!(resolved.context_source, ContextSource::Catalog);
        assert_eq!(resolved.max_output_tokens, Some(16_000));
        assert_eq!(
            resolved.pricing,
            Some(Pricing { input_usd_per_mtok: 0.5, output_usd_per_mtok: 1.5 })
        );
        assert!(resolved.verification.is_verified());
    }

    #[test]
    fn fallback_when_model_is_unknown() {
        let resolved =
            resolve_context_in(TEST_REGISTRY, UpstreamType::NIM, "vendor/unknown", None, 200_000);
        assert_eq!(resolved.context_window, 200_000);
        assert_eq!(resolved.context_source, ContextSource::Fallback);
        assert!(!resolved.verification.is_verified());
        assert_eq!(resolved.max_output_tokens, None);
        assert_eq!(resolved.pricing, None);
    }

    #[test]
    fn unverified_catalog_never_widens_the_default() {
        let resolved = resolve_context_in(
            TEST_REGISTRY,
            UpstreamType::NIM,
            "vendor/unverified",
            None,
            200_000,
        );
        assert_eq!(resolved.context_window, 1_000_000, "catalog value is still reported");
        assert_eq!(
            resolved.operational_context_window(200_000),
            200_000,
            "unverified guess must not widen the safe default"
        );
    }

    #[test]
    fn unverified_catalog_can_tighten_the_default() {
        const TIGHT: &[CapabilityEntry] = &[CapabilityEntry {
            provider: UpstreamType::NIM,
            model: "vendor/small",
            capabilities: ModelCapabilities {
                context_window: Some(128_000),
                max_output_tokens: None,
                pricing: None,
                verification: Verification::Unverified,
            },
        }];
        let resolved = resolve_context_in(TIGHT, UpstreamType::NIM, "vendor/small", None, 200_000);
        assert_eq!(resolved.operational_context_window(200_000), 128_000);
    }

    #[test]
    fn verified_catalog_widens_the_default() {
        let resolved =
            resolve_context_in(TEST_REGISTRY, UpstreamType::NIM, "vendor/verified", None, 200_000);
        assert_eq!(resolved.operational_context_window(200_000), 500_000);
    }

    #[test]
    fn builtin_nim_candidate_stays_unverified() {
        let caps = lookup(UpstreamType::NIM, "nvidia/nemotron-3-ultra-550b-a55b").unwrap();
        assert_eq!(caps.verification, Verification::Unverified);
        assert_eq!(caps.context_window, Some(1_000_000));
        assert_eq!(caps.max_output_tokens, Some(65_536));
        assert_eq!(caps.pricing, None, "no catalog price is invented");
        // And it must not widen the default while unverified.
        let resolved =
            resolve_context(UpstreamType::NIM, "nvidia/nemotron-3-ultra-550b-a55b", None, 200_000);
        assert_eq!(resolved.operational_context_window(200_000), 200_000);
    }

    #[test]
    fn no_claude_numbers_for_nim() {
        // The registry is keyed by provider+model and has no Claude entries at all: a
        // NIM lookup never returns Claude's 200K/64K figures.
        for entry in REGISTRY {
            assert_eq!(entry.provider, UpstreamType::NIM);
            assert!(!entry.model.starts_with("claude"), "NIM registry must not hold Claude ids");
        }
        assert_eq!(lookup(UpstreamType::NIM, "claude-opus-4-6"), None);
    }

    #[test]
    fn report_headers_expose_effective_values() {
        let report = CapabilityReport {
            provider: UpstreamType::NIM,
            upstream_name: "default".into(),
            model: "vendor/verified".into(),
            context_limit: 500_000,
            context_source: ContextSource::Catalog,
            cc_context_window: 480_000,
            max_output_tokens: Some(16_000),
            pricing: Some(Pricing { input_usd_per_mtok: 0.5, output_usd_per_mtok: 1.5 }),
            verification: Verification::Verified,
        };
        let mut headers = axum::http::HeaderMap::new();
        report.insert_headers(&mut headers);
        assert_eq!(headers["x-nexus-context-limit"], "500000");
        assert_eq!(headers["x-nexus-context-source"], "catalog");
        assert_eq!(headers["x-nexus-context-verified"], "true");
        assert_eq!(headers["x-nexus-cc-context-window"], "480000");
        assert_eq!(headers["x-nexus-max-output"], "16000");
        assert_eq!(headers["x-nexus-catalog-input-price-usd-per-mtok"], "0.5");
        assert_eq!(headers["x-nexus-catalog-output-price-usd-per-mtok"], "1.5");
    }

    #[test]
    fn report_without_catalog_marks_unverified_and_omits_unknowns() {
        let report = CapabilityReport::resolve(
            UpstreamType::NIM,
            "default",
            "vendor/unknown",
            200_000,
            180_000,
            ContextSource::Fallback,
        );
        let mut headers = axum::http::HeaderMap::new();
        report.insert_headers(&mut headers);
        assert_eq!(headers["x-nexus-context-verified"], "false");
        assert!(!headers.contains_key("x-nexus-max-output"));
        assert!(!headers.contains_key("x-nexus-catalog-input-price-usd-per-mtok"));
        assert_eq!(report.verification, Verification::Unverified);
    }

    #[test]
    fn probed_or_pinned_context_is_verified_without_catalog() {
        for source in [ContextSource::Probed, ContextSource::Override] {
            let report = CapabilityReport::resolve(
                UpstreamType::NIM,
                "default",
                "vendor/unknown",
                131_072,
                111_072,
                source,
            );
            assert!(report.context_is_verified(), "{source:?}");
            let mut headers = axum::http::HeaderMap::new();
            report.insert_headers(&mut headers);
            assert_eq!(headers["x-nexus-context-verified"], "true", "{source:?}");
        }
        // A fallback guess is not verified.
        let fallback = CapabilityReport::resolve(
            UpstreamType::NIM,
            "default",
            "vendor/unknown",
            200_000,
            180_000,
            ContextSource::Fallback,
        );
        assert!(!fallback.context_is_verified());
    }
}
