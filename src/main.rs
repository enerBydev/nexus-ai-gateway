mod access_control;
mod adapters;
mod auth;
mod body_limit;
mod capabilities;
mod circuit_breaker;
mod cli;
mod config;
mod config_cmd;
mod cors;
mod diag;
mod error;
mod health;
mod ir;
mod models;
mod paths;
mod provider;
mod proxy;
mod reasoning;
mod scan;
mod setup;
mod str_utils;
mod telemetry;
mod tokenizer;
mod tool_id;
mod transform;
mod watcher;
mod web_fetch;

use axum::response::Response;
use axum::{routing::post, Extension, Router};
use clap::Parser;
use cli::{Cli, Command};
use config::{Config, ConfigSource, ReloadOverrides, SharedConfig};
use metrics_exporter_prometheus::{PrometheusBuilder, PrometheusHandle};
use reqwest::Client;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use tokio::signal::unix::{signal, SignalKind};
use tower_http::trace::TraceLayer;
use tracing_subscriber::{layer::SubscriberExt, util::SubscriberInitExt};

use crate::proxy::retry::{chunk_timeout_secs, thinking_model_chunk_timeout_secs};

/// Global flag — true when server is draining for shutdown.
/// /health endpoint returns 503 when this is true.
/// Retry logic (S8) and config reload (S11) also check this flag.
pub static IS_DRAINING: AtomicBool = AtomicBool::new(false);

use tokio_util::sync::CancellationToken;

/// Global cancellation token — cancelled on shutdown signal.
/// All SSE streams monitor this token via tokio::select! to terminate gracefully.
pub static SHUTDOWN_TOKEN: std::sync::LazyLock<CancellationToken> =
    std::sync::LazyLock::new(CancellationToken::new);

/// Format the crash diagnostic emitted by the panic hook (Issue #72). Kept as a pure
/// function so it can be unit-tested — the hook itself cannot be, because Cargo.toml sets
/// `panic="abort"`, which aborts the test process before any assertion runs.
///
/// `backtrace` is `None` unless a trace was actually captured (see the hook), so the
/// production binary logs a clean `location: message` line with no empty backtrace block.
fn format_panic_report(location: &str, msg: &str, backtrace: Option<&str>) -> String {
    match backtrace {
        Some(bt) => {
            format!("[PANIC] NEXUS panicked at {location}: {msg}\n[PANIC] backtrace:\n{bt}")
        }
        None => format!("[PANIC] NEXUS panicked at {location}: {msg}"),
    }
}

fn main() -> anyhow::Result<()> {
    // Issue #72/#65: log the panic payload + location (+ backtrace when available) before
    // the process aborts. Cargo.toml sets panic="abort", so any panic kills the whole
    // process with no diagnostic by default. eprintln! (not tracing) because the subscriber
    // may not be initialized when the panic fires.
    //
    // The release binary is stripped (Cargo.toml: strip=true) for size, so symbolized
    // backtrace frames only resolve in a debug build. We therefore use Backtrace::capture()
    // (which honors RUST_BACKTRACE) and append the backtrace section only when one was
    // actually captured — the panic location+message (a #[track_caller] literal) stays
    // useful even in the stripped production binary, with no wall of "<unknown>" frames.
    std::panic::set_hook(Box::new(|info| {
        let location = info
            .location()
            .map(|l| format!("{}:{}:{}", l.file(), l.line(), l.column()))
            .unwrap_or_else(|| "<unknown location>".to_string());
        let msg = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| (*s).to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "<non-string panic payload>".to_string());
        let backtrace = std::backtrace::Backtrace::capture();
        let rendered = (backtrace.status() == std::backtrace::BacktraceStatus::Captured)
            .then(|| backtrace.to_string());
        eprintln!("{}", format_panic_report(&location, &msg, rendered.as_deref()));
    }));

    let cli = Cli::parse();

    if let Some(command) = cli.command {
        match command {
            Command::Stop { pid_file } => {
                let pid_file = pid_file.unwrap_or_else(paths::pid_file);
                stop_gateway(&pid_file)?;
                return Ok(());
            }
            Command::Status { pid_file } => {
                let pid_file = pid_file.unwrap_or_else(paths::pid_file);
                check_status(&pid_file)?;
                return Ok(());
            }
            Command::Scan { env, launcher, check } => {
                handle_scan(env, launcher, check)?;
                return Ok(());
            }
            Command::Setup { quick } => {
                let result = setup::run_setup(quick, cli.config);
                // COR-27: no tracing subscriber in subcommands — flush to stderr.
                crate::diag::flush();
                result?;
                return Ok(());
            }
            Command::Config { action } => {
                let result = config_cmd::handle_config(action, cli.config);
                // COR-27: no tracing subscriber in subcommands — flush to stderr.
                crate::diag::flush();
                result?;
                return Ok(());
            }
        }
    }

    let runtime = tokio::runtime::Runtime::new()?;
    runtime.block_on(async_main(cli))
}

/// Issue #77 I3: Shared config reload core — used by both the SIGHUP handler and the file
/// watcher. Rebuilds the config from the startup snapshot ([`ConfigSource`]) and swaps it
/// into the shared `ArcSwap` only when it is valid; on failure, logs the error and keeps
/// the previous complete snapshot. `source` distinguishes the caller in the log output
/// (e.g. "SIGHUP" vs "auto").
///
/// COR-16: request-scoped components (auth tokens, CORS, body limit, semaphores) read
/// this snapshot directly, so they follow automatically. The circuit-breaker registry is
/// told about the new settings here; its old state is discarded on next access.
fn apply_config_reload(
    shared_config: &SharedConfig,
    config_source: &ConfigSource,
    overrides: &ReloadOverrides,
    circuit_breaker: &proxy::CircuitBreaker,
    source: &str,
) {
    match config_source.apply_reload(shared_config, overrides) {
        Ok(old_maps) => {
            let config = shared_config.load_full();
            circuit_breaker.apply_config(&config);
            tracing::info!(
                "✅ Config {} reloaded: {} model mappings (was {}); runtime: client_auth={}, admin_auth={}, cors_origins={}, body_limit={}B, max_concurrent={}, cb={}",
                source,
                config.model_map.len(),
                old_maps,
                if config.client_auth_token.is_some() { "on" } else { "off" },
                if config.admin_auth_token.is_some() { "on" } else { "off" },
                if config.cors_allowed_origins.is_empty() {
                    "default(localhost:8315)".to_string()
                } else {
                    config.cors_allowed_origins.len().to_string()
                },
                config.max_request_body_bytes,
                config.max_concurrent_per_model,
                if config.cb_enabled { "enabled" } else { "disabled" },
            );
        }
        Err(e) => {
            tracing::error!("❌ Config {} reload failed (keeping previous config): {}", source, e);
        }
    }
}

async fn async_main(cli: Cli) -> anyhow::Result<()> {
    // Capture the environment snapshot once: every reload reuses it, so the
    // precedence (process env > .env) is the same forever and keys deleted from
    // the file cannot survive in the already-mutated process environment.
    let config_source = ConfigSource::capture(cli.config.clone());
    let mut config = config_source.load()?;

    if cli.debug {
        config.debug = true;
    }
    if cli.verbose {
        config.verbose = true;
    }
    if let Some(port) = cli.port {
        config.port = port;
    }
    // Issue #78: --bind overrides BIND_ADDR env (validated; invalid -> loopback).
    if let Some(bind) = cli.bind.clone() {
        config.bind_addr = Config::normalize_bind_addr(&bind);
    }

    let log_level = if config.verbose {
        tracing::Level::TRACE
    } else if config.debug {
        tracing::Level::DEBUG
    } else {
        tracing::Level::INFO
    };

    tracing_subscriber::registry()
        .with(
            tracing_subscriber::EnvFilter::try_from_default_env()
                .unwrap_or_else(|_| format!("nexus_ai_gateway={}", log_level).into()),
        )
        .with(tracing_subscriber::fmt::layer())
        .init();

    // COR-27: configuration warnings were buffered before the subscriber
    // existed; emit them now (later ones go straight to tracing).
    crate::diag::flush();

    // Issue #70: Log config source attribution (tracing must be initialized first)
    config.log_config_sources();

    // SEC-12: state lives in XDG directories; never delete legacy files automatically.
    if let Err(e) = paths::ensure_dir(&paths::state_dir()) {
        tracing::warn!("Could not prepare state directory {}: {e}", paths::state_dir().display());
    }
    for legacy in [
        "/tmp/nexus-ai-gateway.log",
        "/tmp/nexus-ai-gateway.pid",
        "/tmp/nexus-ai-gateway-scan.json",
    ] {
        if std::path::Path::new(legacy).exists() {
            let new_path =
                if legacy.ends_with(".log") { paths::log_file() } else { paths::state_dir() };
            tracing::warn!(
                "Legacy state at {}; new state lives in {}. Remove the old file after verifying the migration.",
                legacy,
                new_path.display()
            );
        }
    }

    // SEC-09: pre-register configured ids so bounded metric labels keep them exact.
    for id in config
        .model_map
        .keys()
        .cloned()
        .chain(config.model_map.values().map(|route| route.target_model.clone()))
        .chain(config.reasoning_model.clone())
        .chain(config.completion_model.clone())
    {
        crate::telemetry::metrics::register_model_label(&id);
    }

    // v0.18.0: Install Prometheus metrics recorder
    let prometheus_handle =
        PrometheusBuilder::new().install_recorder().expect("Failed to install Prometheus recorder");

    // Log telemetry disabled reason (config loads before logging, so we defer the message here)
    if !config.telemetry_enabled {
        if let Some(ref reason) = config.telemetry_disabled_reason {
            tracing::warn!("[WARN] Telemetry auto-disabled: {reason}");
        }
    }

    // v0.18.0: Initialize telemetry (privacy-first analytics)
    // CR fix: Pass beacon_url + explicit failure logging
    let telemetry_ctx = crate::telemetry::TelemetryContext::init(
        config.telemetry_enabled,
        &config.telemetry_db_path,
        &config.telemetry_secret_path,
        config.telemetry_retention_days,
        config.telemetry_beacon_url.clone(),
    );
    if config.telemetry_enabled && telemetry_ctx.is_none() {
        tracing::warn!(
            "[WARN] Telemetry was enabled but initialization failed — running without telemetry"
        );
    }

    // Spawn daily beacon task only when URL and explicit token are configured.
    if config.telemetry_beacon_url.is_some() && config.beacon_auth_token.is_none() {
        tracing::warn!("[WARN] Telemetry beacon not started: BEACON_AUTH_TOKEN is not set");
    }
    if let Some(ref beacon_url) = config.telemetry_beacon_url {
        if let (Some(tctx), Some(auth_token)) =
            (telemetry_ctx.as_ref(), config.beacon_auth_token.as_ref())
        {
            let beacon_config = crate::telemetry::beacon::BeaconConfig {
                url: beacon_url.clone(),
                instance_id: crate::telemetry::beacon::compute_instance_id(
                    &hostname::get().unwrap_or_default().to_string_lossy(),
                    tctx.secret.as_bytes(),
                ),
                version: env!("CARGO_PKG_VERSION").to_string(),
                auth_token: auth_token.clone(),
            };
            let store = tctx.store.clone();
            tokio::spawn(async move {
                // Warm-up: wait 5 minutes before first beacon
                tokio::time::sleep(std::time::Duration::from_secs(300)).await;
                loop {
                    if let Ok(stats) = store.get_daily_stats(1) {
                        if let Some(latest) = stats.into_iter().next() {
                            if let Err(e) =
                                crate::telemetry::beacon::send_beacon(&beacon_config, &latest).await
                            {
                                tracing::debug!("📡 Telemetry beacon failed: {e}");
                            }
                        }
                    }
                    // Wait 24 hours
                    tokio::time::sleep(std::time::Duration::from_secs(86400)).await;
                }
            });
            tracing::info!("📡 Telemetry beacon task spawned (url={})", beacon_url);
        }
    }

    tracing::info!("Starting NEXUS-AI-Gateway v{}", env!("CARGO_PKG_VERSION"));
    tracing::info!("Port: {}", config.port);
    tracing::info!("Upstream URL: {}", config.base_url);

    // Phase 3.4: Startup scan of CC binary
    match scan::scan_cc_binary() {
        Ok(result) => {
            tracing::info!(
                "[SCAN] CC scan: {} models, {} tools, {} capabilities",
                result.models.len(),
                result.tools.len(),
                result.capabilities.len()
            );
        }
        Err(e) => {
            tracing::warn!("[WARN] CC binary scan skipped: {}", e);
        }
    }
    if let Some(ref model) = config.reasoning_model {
        tracing::info!("Reasoning Model Override: {}", model);
    }
    if let Some(ref model) = config.completion_model {
        tracing::info!("Completion Model Override: {}", model);
    }
    tracing::info!(
        "WebFetch Interceptor: {}",
        if config.web_fetch_enabled { "enabled" } else { "disabled" }
    );
    if config.api_key.is_some() {
        tracing::info!("API Key: configured");
    } else {
        tracing::info!("API Key: not set (using unauthenticated endpoint)");
    }

    let client = Client::builder()
        // CR1-fix: NO global timeout — it kills legitimate streams of 4-6 min.
        // read_timeout is per-chunk: resets on each chunk received from upstream.
        // Streams can run 10+ min as long as data keeps flowing.
        // Non-streaming requests use per-request .timeout(300s) in retry.rs.
        // Issue #79: use the largest configured chunk timeout as the client-level backstop so a
        // thinking model's longer per-model timeout (enforced in the streaming select-loop) is
        // the real limit, not this read_timeout. Non-thinking models are still cut at
        // CHUNK_TIMEOUT_SECS by the streaming loop.
        .read_timeout(std::time::Duration::from_secs(
            chunk_timeout_secs().max(thinking_model_chunk_timeout_secs()),
        ))
        .connect_timeout(std::time::Duration::from_secs(10))
        // v0.12.0: HTTP Client Hardening (Gap #3, #4)
        .pool_max_idle_per_host(50) // Increased from 10 for multi-agent scenarios
        .pool_idle_timeout(std::time::Duration::from_secs(30)) // Faster release
        .use_rustls_tls()
        // REMOVED: http2_prior_knowledge - breaks HTTP/1.1-only upstreams
        // HTTP/2 is still used via ALPN negotiation when available
        .tcp_nodelay(true) // Reduce latency
        .tcp_keepalive(Some(std::time::Duration::from_secs(60))) // Detect dead connections
        .build()?;

    // v5.0: Auto-discovery model capabilities cache
    let model_cache: proxy::ModelCache =
        Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));

    // v5.0: Per-model concurrency semaphores (Doc1b)
    let model_semaphores: proxy::ModelSemaphores =
        Arc::new(tokio::sync::RwLock::new(std::collections::HashMap::new()));

    // v8.0: Per-model token calibration factors (EMA-based, converges to ~98% accuracy)
    let calibration_factors = tokenizer::CalibrationFactors::new();
    // v0.12.0: Circuit breaker for upstream protection
    // v0.14.1: Configurable CB via CB_ENABLED, CB_THRESHOLD, CB_RECOVERY_SECS
    // Issue #73: per-model circuit breaker (one CB per upstream model, not global)
    let circuit_breaker: proxy::CircuitBreaker =
        Arc::new(proxy::concurrency::CircuitBreakerMap::new(
            config.cb_enabled,
            config.cb_threshold,
            config.cb_recovery_secs,
        ));
    tracing::info!(
        "Circuit breaker: {} (threshold={}, recovery={}s)",
        if config.cb_enabled { "ENABLED" } else { "disabled" },
        config.cb_threshold,
        config.cb_recovery_secs,
    );

    // Issue #69: Startup model health check is scheduled AFTER the listeners are
    // bound (see below) so it can never delay accepting requests.

    // Startup-resolved values a reload must preserve: the listeners are bound once.
    let reload_overrides = ReloadOverrides {
        debug: config.debug,
        verbose: config.verbose,
        port: Some(config.port),
        bind: Some(config.bind_addr.clone()),
        admin_port: Some(config.admin_port),
        admin_bind: Some(config.admin_bind_addr.clone()),
    };

    let config: SharedConfig = Arc::new(arc_swap::ArcSwap::from(Arc::new(config)));

    {
        let cfg = config.load();
        if cfg.cors_allowed_origins.is_empty() {
            tracing::info!(
                "CORS: default — localhost:8315 only (set CORS_ALLOWED_ORIGINS to customize)"
            );
        } else {
            tracing::info!(
                "CORS: allowing {} origin(s) (hot-reloadable)",
                cfg.cors_allowed_origins.len()
            );
        }
        if cfg.client_auth_token.is_some() {
            tracing::info!("Client authentication: enabled for /v1/messages (hot-reloadable)");
        } else {
            tracing::info!("Client authentication: disabled for /v1/messages (hot-reloadable)");
        }
        if cfg.admin_auth_token.is_some() {
            tracing::info!("Admin authentication: enabled (hot-reloadable)");
        } else {
            tracing::warn!("Admin authentication: disabled (ADMIN_AUTH_TOKEN not set)");
        }
    }

    // Client auth is scoped to the model routes: /health and unknown paths stay probeable.
    // The middleware is always mounted and reads the token from the shared config, so
    // enabling/rotating/removing it via reload takes effect without a restart (COR-16).
    let client_auth = auth::AuthState { config: config.clone(), scope: auth::TokenScope::Client };
    let main_messages = Router::new()
        .route("/v1/messages", post(proxy::proxy_handler))
        .layer(axum::middleware::from_fn_with_state(config.clone(), body_limit::enforce_body_limit))
        // The dynamic middleware above is the only body limit on this route.
        .layer(axum::extract::DefaultBodyLimit::disable());
    let messages = main_messages
        .merge(count_tokens_router(config.clone()))
        .route_layer(axum::middleware::from_fn_with_state(client_auth, auth::require_token));
    let app = Router::new()
        .route("/health", axum::routing::get(health_handler))
        .merge(messages)
        .layer(Extension(config.clone()))
        .layer(Extension(client.clone()))
        .layer(Extension(model_cache))
        .layer(Extension(model_semaphores))
        .layer(Extension(calibration_factors))
        .layer(Extension(circuit_breaker.clone()))
        .layer(Extension(prometheus_handle.clone()))
        .layer(TraceLayer::new_for_http())
        .layer(Extension(telemetry_ctx.clone()))
        .layer(axum::middleware::from_fn_with_state(config.clone(), cors::cors_middleware));

    // Issue #78 (Solution B): optional IP allowlist (defense-in-depth).
    // Read directly from env, mirroring the CORS pattern above. The opt-in is based on
    // whether ALLOWED_IPS is *set*, not on whether it parses to entries: if it is set but
    // yields no valid entries, we FAIL CLOSED (mount the middleware -> loopback-only)
    // rather than silently allowing everyone. When unset, the bind address governs.
    let raw_allowed_ips = std::env::var("ALLOWED_IPS").unwrap_or_default();
    let allowlist = access_control::IpAllowlist::parse(&raw_allowed_ips);
    let allowlist_configured = !raw_allowed_ips.trim().is_empty();
    let app = if !allowlist_configured {
        tracing::info!(
            "Access control: ALLOWED_IPS not set — all client IPs allowed (bind address governs exposure)"
        );
        app
    } else {
        if allowlist.is_empty() {
            tracing::warn!(
                "Access control: ALLOWED_IPS is set but no valid CIDR/IP entries parsed — enforcing loopback-only until fixed"
            );
        }
        tracing::info!(
            "Access control: ALLOWED_IPS active — {} network(s) permitted (loopback always allowed)",
            allowlist.len()
        );
        app.layer(axum::middleware::from_fn_with_state(
            allowlist.clone(),
            access_control::ip_allowlist_middleware,
        ))
    };

    // SEC-05: admin surface (metrics/analytics) lives on its own listener.
    // Auth is always mounted and reads the token from the shared config, so a reload
    // can enable, rotate or remove it (COR-16).
    let admin_auth = auth::AuthState { config: config.clone(), scope: auth::TokenScope::Admin };
    let admin_app = Router::new()
        .route("/metrics", axum::routing::get(metrics_handler))
        .route("/analytics", axum::routing::get(analytics_handler))
        .route("/health", axum::routing::get(health_handler))
        .layer(Extension(prometheus_handle.clone()))
        .layer(Extension(telemetry_ctx.clone()))
        .layer(axum::middleware::from_fn_with_state(admin_auth, auth::require_token));
    let admin_app = if allowlist_configured {
        admin_app.layer(axum::middleware::from_fn_with_state(
            allowlist,
            access_control::ip_allowlist_middleware,
        ))
    } else {
        admin_app
    };

    // Issue #78: bind to the configured address (default 127.0.0.1, opt-in 0.0.0.0)
    // instead of the previously hardcoded 0.0.0.0 (v0.11.0 CR-04). Build a typed
    // SocketAddr so IPv6 binds (e.g. [::1]) are formatted correctly.
    let (addr, admin_addr) = {
        let cfg = config.load();
        if auth::admin_bind_requires_token(&cfg.admin_bind_addr, cfg.admin_auth_token.as_deref()) {
            anyhow::bail!(
                "ADMIN_BIND_ADDR={} is not loopback and ADMIN_AUTH_TOKEN is not set; refusing to expose /metrics and /analytics",
                cfg.admin_bind_addr
            );
        }
        let addr = Config::resolve_socket_addr(&cfg.bind_addr, cfg.port)?;
        let admin_addr = Config::resolve_socket_addr(&cfg.admin_bind_addr, cfg.admin_port)?;
        if addr == admin_addr {
            anyhow::bail!(
                "Admin listener must differ from the main listener (both {addr}); set ADMIN_PORT or ADMIN_BIND_ADDR"
            );
        }
        (addr, admin_addr)
    };
    let listener = tokio::net::TcpListener::bind(addr).await?;
    let admin_listener = tokio::net::TcpListener::bind(admin_addr).await?;

    // Issue #78: warn loudly when reachable beyond localhost so exposure is never silent.
    // The warning escalates when no ALLOWED_IPS is configured (fully open proxy).
    if !addr.ip().is_loopback() {
        if allowlist_configured {
            tracing::warn!(
                "[WARN]  NEXUS is bound to {addr} (reachable beyond localhost); access restricted by ALLOWED_IPS."
            );
        } else {
            tracing::warn!(
                "[WARN]  NEXUS is bound to {addr} with NO ALLOWED_IPS set - ANY host that can reach this \
                 address may use the proxy (and spend your upstream API credits). Set ALLOWED_IPS and/or add \
                 a firewall rule (scripts/harden-firewall.sh)."
            );
        }
    }

    tracing::info!("Listening on {}", addr);
    tracing::info!("Admin listener on {} (/metrics, /analytics)", admin_addr);
    tracing::info!("Proxy ready to accept requests");

    // COR-18: probe upstreams in the background, in parallel, AFTER the listeners are
    // bound. Health is informational only: a slow or dead upstream must never delay
    // startup, and each probe uses its own upstream's dialect.
    if config.load().disable_health_check {
        tracing::info!("[HEALTH] Startup health check disabled (DISABLE_HEALTH_CHECK=true)");
    } else {
        let health_config = config.load_full();
        let health_client = client.clone();
        tokio::spawn(async move {
            let results = health::check_model_health(&health_config, &health_client).await;
            health::log_health_summary(&results);
        });
    }

    {
        let cfg = config.load();
        tracing::info!(
            "Concurrency: {} per model, {}s permit timeout",
            cfg.max_concurrent_per_model,
            cfg.permit_timeout_secs
        );
    }

    // Hot-reload config on SIGHUP
    let reload_config = config.clone();
    // v0.11.0 (HI-06): Serialize reloads — prevent SIGHUP/watcher race
    let reload_in_progress = Arc::new(AtomicBool::new(false));
    let reload_flag_sighup = reload_in_progress.clone();
    let reload_flag_watcher = reload_in_progress.clone();
    // COR-16: both reload paths share the same startup snapshot (env + file path).
    let reload_source_sighup = Arc::new(config_source);
    let reload_source_watcher = reload_source_sighup.clone();
    let reload_overrides_sighup = reload_overrides.clone();
    let reload_overrides_watcher = reload_overrides.clone();
    let reload_cb_sighup = circuit_breaker.clone();
    let reload_cb_watcher = circuit_breaker.clone();
    tokio::spawn(async move {
        let mut sighup = signal(SignalKind::hangup()).expect("Failed to register SIGHUP handler");
        loop {
            sighup.recv().await;
            // S11: Skip config reload if server is draining for shutdown
            if IS_DRAINING.load(std::sync::atomic::Ordering::Relaxed) {
                tracing::warn!("🛑 Server is draining — skipping SIGHUP config reload");
                continue;
            }
            tracing::info!("🔄 SIGHUP received — reloading config...");
            // v0.11.0 (HI-06): Skip if another reload is already in progress
            if reload_flag_sighup
                .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
                .is_err()
            {
                tracing::warn!("[WARN] Config reload already in progress (SIGHUP skipped)");
                continue;
            }
            apply_config_reload(
                &reload_config,
                &reload_source_sighup,
                &reload_overrides_sighup,
                &reload_cb_sighup,
                "SIGHUP",
            );
            reload_flag_sighup.store(false, Ordering::SeqCst);
        }
    });

    // fix#52: File watcher with notify direct + 5-layer protection stack
    // Layer 1: notify v8 direct — filter ModifyKind::Data (excludes ACCESS/OPEN)
    // Layer 2: Manual debounce (10s) via tokio::select!
    // Layer 3: mtime check (defense-in-depth)
    // Layer 4: Cooldown 15s > debounce 10s (prevents burst reloads)
    // Layer 5: AtomicBool serialization (prevents concurrent SIGHUP+watcher reload)
    let watch_config = config.clone();
    tokio::spawn(async move {
        use notify::event::ModifyKind;
        use notify::{Event, EventKind, RecursiveMode, Watcher};

        // Derive watch_path from the same source that was actually loaded at
        // startup (COR-16): watching a different file than the one feeding the
        // config is how stale values used to survive. Custom --config still wins;
        // when no file was loaded, keep the historical default location.
        let env_path = {
            let startup = watch_config.load();
            startup.env_file_path.clone().or_else(|| startup.config_path.clone())
        }
        .unwrap_or_else(|| {
            std::env::var("HOME")
                .map(|h| std::path::PathBuf::from(h).join(".nexus-ai-gateway.env"))
                .unwrap_or_else(|_| std::path::PathBuf::from(".env"))
        });

        if !env_path.exists() {
            tracing::warn!("👁 File watcher: {} not found, skipping", env_path.display());
            return;
        }

        let (tx, mut rx) = tokio::sync::mpsc::channel::<()>(16);
        let rt = tokio::runtime::Handle::current();

        // Layer 1: notify direct — filter only Modify(Data) events
        let mut watcher =
            match notify::recommended_watcher(move |res: Result<Event, notify::Error>| {
                if let Ok(event) = res {
                    if matches!(event.kind, EventKind::Modify(ModifyKind::Data(_))) {
                        let tx = tx.clone();
                        rt.spawn(async move {
                            let _ = tx.send(()).await;
                        });
                    }
                }
            }) {
                Ok(w) => w,
                Err(e) => {
                    tracing::warn!("👁 File watcher init failed: {} (SIGHUP still works)", e);
                    return;
                }
            };

        if let Err(e) = watcher.watch(&env_path, RecursiveMode::NonRecursive) {
            tracing::warn!("👁 Cannot watch {}: {} (SIGHUP still works)", env_path.display(), e);
            return;
        }

        tracing::info!(
            "👁 Watching {} for changes (notify direct, 10s debounce, mtime check, 15s cooldown)",
            env_path.display()
        );

        // Layer 3: mtime tracking (defense-in-depth against spurious Modify events)
        let mut last_mtime = std::fs::metadata(&env_path).and_then(|m| m.modified()).ok();

        // Layer 4: Cooldown (15s > debounce 10s — prevents burst reloads)
        let mut last_reload = std::time::Instant::now() - std::time::Duration::from_secs(20); // Allow first reload immediately

        // Layer 2: Manual debounce with tokio::select!
        let debounce = std::time::Duration::from_secs(10);
        let debounce_sleep = tokio::time::sleep(debounce);
        tokio::pin!(debounce_sleep);
        // Reset to "now" so the first select! branch fires immediately on the first event
        debounce_sleep.as_mut().reset(tokio::time::Instant::now());

        loop {
            tokio::select! {
                // New Modify event arrived -> reset debounce timer
                _ = rx.recv() => {
                    debounce_sleep.as_mut().reset(tokio::time::Instant::now() + debounce);
                }
                // Debounce expired -> proceed with reload pipeline
                _ = debounce_sleep.as_mut() => {
                    // S11: Skip if server is draining
                    if IS_DRAINING.load(std::sync::atomic::Ordering::Relaxed) {
                        tracing::debug!("🛑 Server is draining — skipping file watcher reload");
                        debounce_sleep.as_mut().reset(tokio::time::Instant::now() + debounce);
                        continue;
                    }

                    // Layer 3: mtime check (defense-in-depth)
                    let current_mtime = std::fs::metadata(&env_path)
                        .and_then(|m| m.modified())
                        .ok();
                    if current_mtime == last_mtime {
                        tracing::debug!("🔄 .env modify event but mtime unchanged — skipping reload");
                        debounce_sleep.as_mut().reset(tokio::time::Instant::now() + debounce);
                        continue;
                    }
                    last_mtime = current_mtime;

                    // Layer 4: Cooldown check (15s minimum between reloads)
                    if last_reload.elapsed().as_secs() < 15 {
                        tracing::debug!(
                            "🔄 .env change debounced (cooldown {}s < 15s)",
                            last_reload.elapsed().as_secs()
                        );
                        debounce_sleep.as_mut().reset(tokio::time::Instant::now() + debounce);
                        continue;
                    }
                    last_reload = std::time::Instant::now();

                    // Layer 5: AtomicBool serialization
                    if reload_flag_watcher
                        .compare_exchange(false, true, Ordering::SeqCst, Ordering::Relaxed)
                        .is_err()
                    {
                        tracing::warn!("[WARN] Config reload already in progress (watcher skipped)");
                        debounce_sleep.as_mut().reset(tokio::time::Instant::now() + debounce);
                        continue;
                    }

                    tracing::info!("🔄 .env changed — auto-reloading config...");
                    apply_config_reload(
                        &watch_config,
                        &reload_source_watcher,
                        &reload_overrides_watcher,
                        &reload_cb_watcher,
                        "auto",
                    );
                    reload_flag_watcher.store(false, Ordering::SeqCst);

                    // Reset timer for next cycle
                    debounce_sleep.as_mut().reset(tokio::time::Instant::now() + debounce);
                }
            }
        }
    });

    // v0.13.0: Graceful shutdown with configurable drain timeout
    let drain_timeout_secs: u64 =
        std::env::var("DRAIN_TIMEOUT_SECS").ok().and_then(|v| v.parse().ok()).unwrap_or(30);
    tracing::info!("Drain timeout: {}s", drain_timeout_secs);

    // CR4/CR8 fix: Server must be spawned immediately so it starts accepting
    // connections. Drain timeout starts only AFTER the shutdown signal.
    // We use a dedicated CancellationToken for the server's graceful shutdown,
    // separate from SHUTDOWN_TOKEN (which cancels SSE streams). The flow is:
    // 1. Server is spawned — begins serving immediately
    // 2. shutdown_signal() fires -> sets IS_DRAINING, cancels SHUTDOWN_TOKEN
    // 3. We then cancel server_shutdown_token -> server stops accepting
    // 4. Drain timeout starts -> races against server task completing
    let server_shutdown_token = tokio_util::sync::CancellationToken::new();
    let admin_ct_for_graceful = server_shutdown_token.clone();
    let admin_handle = tokio::spawn(async move {
        axum::serve(
            admin_listener,
            admin_app.into_make_service_with_connect_info::<std::net::SocketAddr>(),
        )
        .with_graceful_shutdown(async move { admin_ct_for_graceful.cancelled().await })
        .await
    });
    let server_ct_for_graceful = server_shutdown_token.clone();
    let server_handle = tokio::spawn(async move {
        axum::serve(listener, app.into_make_service_with_connect_info::<std::net::SocketAddr>())
            .with_graceful_shutdown(async move {
                server_ct_for_graceful.cancelled().await;
            })
            .await
    });

    // Phase 1: Normal serving — wait for shutdown signal
    // (sets IS_DRAINING=true, cancels SHUTDOWN_TOKEN for SSE streams)
    shutdown_signal().await;

    // Phase 2: Signal server to stop accepting new connections
    server_shutdown_token.cancel();

    // Phase 3: Drain — race server task completion against drain timeout
    let drain_timeout = tokio::time::Duration::from_secs(drain_timeout_secs);
    tokio::select! {
        result = server_handle => {
            match result {
                Ok(Ok(())) => {
                    tracing::info!("✅ Shutdown complete: all connections drained before timeout");
                }
                Ok(Err(e)) => {
                    tracing::error!("Server error: {}", e);
                }
                Err(e) => {
                    tracing::error!("Server task failed: {}", e);
                }
            }
        }
        _ = tokio::time::sleep(drain_timeout) => {
            tracing::warn!(
                "[TIMEOUT] Drain timeout ({}s) exceeded — forcing shutdown ({} active connections)",
                drain_timeout_secs,
                proxy::ACTIVE_CONNECTIONS.load(Ordering::Relaxed)
            );
        }
    }
    let _ = admin_handle.await;

    Ok(())
}
async fn health_handler() -> Response {
    if IS_DRAINING.load(Ordering::Relaxed) {
        return Response::builder()
            .status(503)
            .header("content-type", "text/plain")
            .body("Service Unavailable: draining for shutdown".into())
            .unwrap();
    }
    Response::builder().status(200).header("content-type", "text/plain").body("OK".into()).unwrap()
}

/// Phase 4.5: Prometheus metrics endpoint
async fn metrics_handler(Extension(prometheus_handle): Extension<PrometheusHandle>) -> Response {
    let response_body = prometheus_handle.render();
    Response::builder()
        .status(200)
        .header("content-type", "text/plain; charset=utf-8")
        .body(response_body.into())
        .unwrap()
}

/// v0.18.0: Analytics endpoint — returns aggregated telemetry stats (zero PII)
async fn analytics_handler(
    Extension(telemetry_ctx): Extension<Option<crate::telemetry::TelemetryContext>>,
) -> Response {
    let Some(ctx) = telemetry_ctx else {
        return Response::builder()
            .status(200)
            .header("content-type", "application/json")
            .body(r#"{"error":"telemetry_disabled"}"#.into())
            .unwrap();
    };

    match tokio::task::spawn_blocking(move || ctx.store.get_daily_stats(30)).await {
        Ok(Ok(stats)) => {
            let body = serde_json::to_string(&stats).unwrap_or_else(|_| "[]".to_string());
            Response::builder()
                .status(200)
                .header("content-type", "application/json")
                .body(body.into())
                .unwrap()
        }
        _ => Response::builder()
            .status(500)
            .header("content-type", "application/json")
            .body(r#"{"error":"query_failed"}"#.into())
            .unwrap(),
    }
}

/// Shutdown signal handler for graceful shutdown
/// Handles SIGINT (Ctrl+C) and SIGTERM
async fn shutdown_signal() {
    // Handle SIGINT (Ctrl+C)
    let ctrl_c = async {
        tokio::signal::ctrl_c().await.expect("Failed to install CTRL+C handler");
    };

    // Handle SIGTERM (Unix only)
    #[cfg(unix)]
    let sigterm = async {
        tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("Failed to install SIGTERM handler")
            .recv()
            .await;
    };

    // On non-Unix, only wait for Ctrl+C
    #[cfg(not(unix))]
    let sigterm = std::future::pending::<()>();

    tokio::select! {
        _ = ctrl_c => {
            tracing::info!("🛑 CTRL+C received, draining connections...");
        },
        _ = sigterm => {
            tracing::info!("🛑 SIGTERM received, draining connections...");
        },
    }

    // Signal that server is draining — /health returns 503, retries fail-fast
    IS_DRAINING.store(true, Ordering::Relaxed);
    SHUTDOWN_TOKEN.cancel();
    let active = proxy::ACTIVE_CONNECTIONS.load(Ordering::Relaxed);
    tracing::info!("🔄 Draining {} active connections...", active);
}

/// `/v1/messages/count_tokens` with the same body limit and Anthropic-shaped
/// rejections as the main proxy route.
fn count_tokens_router(config: SharedConfig) -> Router {
    Router::new()
        .route("/v1/messages/count_tokens", post(count_tokens_handler))
        .layer(axum::middleware::from_fn_with_state(config, body_limit::enforce_body_limit))
        .layer(axum::extract::DefaultBodyLimit::disable())
}

/// Phase 12.2: Token count estimation endpoint
/// v7.0: Delegates to tokenizer module (tiktoken cl100k_base, ~95% accuracy)
async fn count_tokens_handler(
    req: Result<axum::Json<serde_json::Value>, axum::extract::rejection::JsonRejection>,
) -> Result<axum::Json<serde_json::Value>, crate::error::ProxyError> {
    let axum::Json(req) = req.map_err(crate::error::json_rejection_to_proxy_error)?;
    let input_tokens = tokenizer::estimate_input_tokens(&req);
    Ok(axum::Json(serde_json::json!({
        "input_tokens": input_tokens
    })))
}

fn handle_scan(env: bool, launcher: bool, check: bool) -> anyhow::Result<()> {
    let scan_result = scan::scan_cc_binary().map_err(|e| anyhow::anyhow!(e))?;

    if check {
        // Just check for updates against saved state
        let state_path = paths::scan_snapshot();

        if let Some(old_scan) = watcher::CCWatcher::load_state(&state_path) {
            if old_scan.binary_sha256 == scan_result.binary_sha256 {
                println!(
                    "✅ CC binary unchanged (SHA256: {}...{})",
                    &scan_result.binary_sha256[..8],
                    &scan_result.binary_sha256[scan_result.binary_sha256.len() - 8..]
                );
            } else {
                println!("[WARN] CC binary UPDATED!");
                println!(" Old: {}", old_scan.binary_sha256);
                println!(" New: {}", scan_result.binary_sha256);
                let new_models: Vec<&str> = scan_result
                    .models
                    .iter()
                    .filter(|m| !old_scan.models.iter().any(|o| o.id == m.id))
                    .map(|m| m.id.as_str())
                    .collect();
                if !new_models.is_empty() {
                    println!(" New models: {:?}", new_models);
                }
            }
        } else {
            println!("ℹ️ No previous scan found, performing initial scan");
            scan::display_scan(&scan_result);
        }

        // Save new state
        let watcher = watcher::CCWatcher::new(
            std::path::PathBuf::from(&scan_result.binary_path),
            scan_result.binary_sha256.clone(),
            Some(scan_result),
        );
        watcher.save_state().map_err(|e| anyhow::anyhow!(e))?;
        return Ok(());
    }

    if env {
        let template = scan::generate_env_template(&scan_result);
        print!("{}", template);
        return Ok(());
    }

    if launcher {
        let script = scan::generate_launcher_script(&scan_result);
        print!("{}", script);
        return Ok(());
    }

    // Default: display full scan results
    scan::display_scan(&scan_result);
    Ok(())
}

/// systemd user unit used for deployments (`scripts/nexus-ai-gateway.service`).
const SYSTEMD_UNIT: &str = "nexus-ai-gateway";

/// Whether the systemd user unit is active. `None` when systemctl cannot run
/// (not installed, no user manager) so callers never mistake "unknown" for "inactive".
fn systemd_unit_active() -> Option<bool> {
    let status = std::process::Command::new("systemctl")
        .args(["--user", "is-active", "--quiet", SYSTEMD_UNIT])
        .status()
        .ok()?;
    Some(status.success())
}

/// Ask systemd to stop the unit. `None` when systemctl cannot run.
fn systemd_stop_unit() -> Option<bool> {
    std::process::Command::new("systemctl")
        .args(["--user", "stop", SYSTEMD_UNIT])
        .status()
        .ok()
        .map(|status| status.success())
}

/// Read and sanity-check a PID file. PID 0/1 are rejected: they are init (or
/// the whole process group) and must never be signalled.
#[cfg(unix)]
fn read_pid_file(pid_file: &std::path::Path) -> anyhow::Result<i32> {
    let raw = std::fs::read_to_string(pid_file)?;
    let pid: i32 = raw
        .trim()
        .parse()
        .map_err(|_| anyhow::anyhow!("Invalid PID in {}: {:?}", pid_file.display(), raw.trim()))?;
    if pid <= 1 {
        anyhow::bail!("Refusing PID {} from {} (not a gateway process)", pid, pid_file.display());
    }
    Ok(pid)
}

/// Whether a process with this PID exists (`kill -0`, unprivileged).
#[cfg(unix)]
fn pid_is_alive(pid: i32) -> bool {
    if pid <= 1 {
        return false;
    }
    std::process::Command::new("kill")
        .args(["-0", &pid.to_string()])
        .status()
        .map(|status| status.success())
        .unwrap_or(false)
}

/// Stop the gateway: the PID file first (graceful drain, then SIGKILL after
/// 30s), otherwise the systemd user unit. Never pretends something was stopped.
#[cfg(unix)]
fn stop_gateway(pid_file: &std::path::Path) -> anyhow::Result<()> {
    if pid_file.exists() {
        let pid = read_pid_file(pid_file)?;
        if pid_is_alive(pid) {
            let term = std::process::Command::new("kill").arg(pid.to_string()).status()?;
            if !term.success() {
                anyhow::bail!("Failed to signal PID {pid}; process may have already exited");
            }
            // S10: wait for a graceful drain (up to 30s) before cleaning up.
            eprintln!("Waiting for gateway (PID: {pid}) to drain...");
            let start = std::time::Instant::now();
            let max_wait = std::time::Duration::from_secs(30);
            while pid_is_alive(pid) {
                if start.elapsed() > max_wait {
                    eprintln!("[WARN] Gateway did not exit after 30s - sending SIGKILL...");
                    let _ =
                        std::process::Command::new("kill").args(["-9", &pid.to_string()]).status();
                    break;
                }
                std::thread::sleep(std::time::Duration::from_millis(500));
            }
            std::fs::remove_file(pid_file)?;
            println!(
                "[OK] Gateway stopped (PID: {pid}, elapsed: {:.1}s)",
                start.elapsed().as_secs_f64()
            );
            return Ok(());
        }
        eprintln!(
            "[WARN] Stale PID file: {} (PID {pid} is not running); removing it",
            pid_file.display()
        );
        let _ = std::fs::remove_file(pid_file);
    } else {
        eprintln!("[INFO] No PID file at {}", pid_file.display());
    }

    match systemd_unit_active() {
        Some(true) => match systemd_stop_unit() {
            Some(true) => {
                println!("[OK] Stopped systemd user unit {SYSTEMD_UNIT}");
                Ok(())
            }
            _ => anyhow::bail!("systemd unit {SYSTEMD_UNIT} is active but could not be stopped"),
        },
        Some(false) => anyhow::bail!(
            "Gateway is not running (no live PID file; systemd unit {SYSTEMD_UNIT} is inactive)"
        ),
        None => {
            anyhow::bail!("Gateway is not running (no live PID file; systemctl is not available)")
        }
    }
}

#[cfg(not(unix))]
fn stop_gateway(_pid_file: &std::path::Path) -> anyhow::Result<()> {
    anyhow::bail!("stop is only supported on Unix systems")
}

/// Report whether the gateway is running, from the PID file or systemd.
#[cfg(unix)]
fn check_status(pid_file: &std::path::Path) -> anyhow::Result<()> {
    if pid_file.exists() {
        let pid = read_pid_file(pid_file)?;
        if pid_is_alive(pid) {
            println!("[OK] Gateway is running (PID: {pid})");
            println!(" PID file: {}", pid_file.display());
            return Ok(());
        }
        eprintln!("[WARN] Stale PID file: {} (PID {pid} is not running)", pid_file.display());
    } else {
        eprintln!("[INFO] No PID file at {}", pid_file.display());
    }

    match systemd_unit_active() {
        Some(true) => {
            println!("[OK] Gateway is running (systemd user unit {SYSTEMD_UNIT})");
            Ok(())
        }
        Some(false) => anyhow::bail!(
            "Gateway is not running (no live PID file; systemd unit {SYSTEMD_UNIT} is inactive)"
        ),
        None => {
            anyhow::bail!("Gateway is not running (no live PID file; systemctl is not available)")
        }
    }
}

#[cfg(not(unix))]
fn check_status(_pid_file: &std::path::Path) -> anyhow::Result<()> {
    anyhow::bail!("status is only supported on Unix systems")
}

// fix#52: Unit tests for file watcher 5-layer protection stack
#[cfg(test)]
#[path = "watcher_test.rs"]
mod watcher_test;

#[cfg(test)]
mod panic_report_tests {
    use super::format_panic_report;

    #[test]
    fn report_with_backtrace_appends_section() {
        let out =
            format_panic_report("src/foo.rs:10:5", "boom", Some("0: alpha_frame\n1: beta_frame"));
        assert!(out.contains("src/foo.rs:10:5"), "location missing: {out}");
        assert!(out.contains("boom"), "message missing: {out}");
        assert!(out.contains("[PANIC] backtrace:"), "backtrace header missing: {out}");
        assert!(out.contains("alpha_frame"), "backtrace body missing: {out}");
        assert!(out.starts_with("[PANIC] NEXUS panicked at"), "prefix missing: {out}");
    }

    #[test]
    fn report_without_backtrace_is_single_line() {
        // Production path (stripped binary, no RUST_BACKTRACE): location + message only,
        // with no empty "backtrace:" block.
        let out = format_panic_report("src/foo.rs:10:5", "boom", None);
        assert_eq!(out, "[PANIC] NEXUS panicked at src/foo.rs:10:5: boom");
        assert!(!out.contains("backtrace"), "should have no backtrace section: {out}");
    }
}

#[cfg(test)]
mod count_tokens_tests {
    use super::*;
    use axum::body::Body;
    use axum::http::{header::CONTENT_TYPE, Request, StatusCode};
    use tower::ServiceExt;

    async fn post_json(limit: usize, body: &str) -> (StatusCode, serde_json::Value) {
        let mut config = Config::minimal_for_tests();
        config.max_request_body_bytes = limit;
        let shared: SharedConfig = Arc::new(arc_swap::ArcSwap::from_pointee(config));
        let response = count_tokens_router(shared)
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/v1/messages/count_tokens")
                    .header(CONTENT_TYPE, "application/json")
                    .body(Body::from(body.to_owned()))
                    .expect("request"),
            )
            .await
            .expect("router response");
        let status = response.status();
        let bytes = axum::body::to_bytes(response.into_body(), usize::MAX).await.expect("body");
        (status, serde_json::from_slice(&bytes).expect("JSON body"))
    }

    #[tokio::test]
    async fn malformed_json_is_anthropic_400() {
        let (status, body) = post_json(1024, "{not json").await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["type"], "error");
        assert_eq!(body["error"]["type"], "invalid_request_error");
    }

    #[tokio::test]
    async fn oversized_body_is_anthropic_413() {
        let body = format!(
            r#"{{"model":"m","messages":[{{"role":"user","content":"{}"}}]}}"#,
            "x".repeat(256)
        );
        let (status, parsed) = post_json(64, &body).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
        assert_eq!(parsed["type"], "error");
        assert_eq!(parsed["error"]["type"], "request_too_large");
    }

    #[tokio::test]
    async fn valid_request_returns_estimate() {
        let (status, body) = post_json(
            1024,
            r#"{"model":"m","messages":[{"role":"user","content":"hello world"}],"max_tokens":10}"#,
        )
        .await;
        assert_eq!(status, StatusCode::OK);
        assert!(body["input_tokens"].as_u64().unwrap_or(0) > 0, "{body}");
    }
}
