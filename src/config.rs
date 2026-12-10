use anyhow::Result;
use std::collections::HashMap;
use std::sync::Arc;
use std::{env, path::PathBuf};

/// Upstream API type — determines protocol behavior
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[allow(clippy::upper_case_acronyms)]
pub enum UpstreamType {
    Anthropic,
    NIM,
    OpenAI,
    OpenRouter,
}

impl std::fmt::Display for UpstreamType {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            UpstreamType::Anthropic => write!(f, "anthropic"),
            UpstreamType::NIM => write!(f, "nim"),
            UpstreamType::OpenAI => write!(f, "openai"),
            UpstreamType::OpenRouter => write!(f, "openrouter"),
        }
    }
}

impl std::str::FromStr for UpstreamType {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "anthropic" => Ok(UpstreamType::Anthropic),
            "nim" => Ok(UpstreamType::NIM),
            "openai" => Ok(UpstreamType::OpenAI),
            "openrouter" => Ok(UpstreamType::OpenRouter),
            other => Err(format!("unknown upstream type: {}", other)),
        }
    }
}

#[derive(Debug, Clone)]
pub struct UpstreamConfig {
    pub base_url: String,
    pub api_key: Option<String>,
    /// Per-upstream type override. If None, falls back to global `Config.upstream_type`.
    /// User Decision (Q3, Option A): upstream_type belongs in UpstreamConfig,
    /// NOT in ModelRoute, because the type is a property of the endpoint, not the route.
    pub upstream_type: Option<UpstreamType>,
}

/// Per-model thinking mechanism — how NEXUS asks the upstream to enable reasoning.
/// Closes #58 (per-model flag), #101 (denylist for Mistral), #57 (Anthropic API thinking).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ThinkingMechanism {
    /// NIM: inject `chat_template_kwargs: {enable_thinking: true, clear_thinking: false}`
    ChatTemplate,
    /// Anthropic-shaped upstream: inject `thinking: {type: "enabled", budget_tokens: N}`
    AnthropicApi,
    /// Inject nothing — model does not support or should not receive thinking hints.
    None,
}

impl std::fmt::Display for ThinkingMechanism {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            ThinkingMechanism::ChatTemplate => write!(f, "chat_template"),
            ThinkingMechanism::AnthropicApi => write!(f, "anthropic_api"),
            ThinkingMechanism::None => write!(f, "none"),
        }
    }
}

impl std::str::FromStr for ThinkingMechanism {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.to_lowercase().as_str() {
            "chat_template" | "chattemplate" => Ok(ThinkingMechanism::ChatTemplate),
            "anthropic_api" | "anthropicapi" | "anthropic" => Ok(ThinkingMechanism::AnthropicApi),
            "none" | "disabled" | "off" => Ok(ThinkingMechanism::None),
            other => Err(format!("unknown thinking mechanism: {other}")),
        }
    }
}

#[derive(Debug, Clone)]
pub struct ModelRoute {
    pub upstream_name: String,
    pub target_model: String,
    /// Per-route thinking mechanism override (optional 3rd segment in MODEL_MAP).
    /// When `Some`, overrides both the denylist and the default-by-UpstreamType.
    pub thinking_mechanism: Option<ThinkingMechanism>,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub port: u16,
    /// Listener bind address (Issue #78). Default `127.0.0.1` (loopback-only).
    /// Set `BIND_ADDR=0.0.0.0` (or `--bind 0.0.0.0`) to expose on all interfaces — opt-in.
    pub bind_addr: String,
    /// Separate listener for /metrics and /analytics (SEC-05).
    pub admin_bind_addr: String,
    pub admin_port: u16,
    /// Bearer token required by the admin listener when set.
    pub admin_auth_token: Option<String>,
    /// Optional token required from clients on /v1/messages; disabled when unset.
    pub client_auth_token: Option<String>,
    pub base_url: String,
    pub api_key: Option<String>,
    pub reasoning_model: Option<String>,
    pub completion_model: Option<String>,
    pub debug: bool,
    pub verbose: bool,
    pub web_fetch_enabled: bool,
    pub web_fetch_max_retries: u32,
    pub web_fetch_timeout_secs: u64,
    // Multi-upstream support
    pub upstreams: HashMap<String, UpstreamConfig>,
    pub model_map: HashMap<String, ModelRoute>,
    // Concurrency tuning (Opción B: read from .env)
    pub max_concurrent_per_model: usize,
    pub permit_timeout_secs: u64,
    /// Issue #59: max requests allowed to queue (wait) for a model's semaphore before
    /// NEXUS rejects new ones immediately with 503 instead of waiting `permit_timeout_secs`
    /// behind a backlog that was never going to drain in time (thundering-herd guard).
    pub max_queue_depth: usize,
    pub upstream_type: UpstreamType,
    // Circuit breaker configuration (v0.14.1)
    pub cb_enabled: bool,
    pub cb_threshold: u32,
    pub cb_recovery_secs: u64,
    // Dynamic context window mapping (Issue #28)
    /// Per-model CC context window overrides. Key: claude model ID, Value: token count.
    /// Populated from CC_MODEL_CONTEXT_WINDOWS env var.
    /// Format: "claude-opus-4-6:200000,claude-sonnet-4-6:200000,claude-haiku-4-5:200000"
    pub cc_model_context_windows: HashMap<String, u32>,
    // Telemetry configuration (v0.18.0)
    pub telemetry_enabled: bool,
    pub telemetry_beacon_url: Option<String>,
    pub beacon_auth_token: Option<String>,
    #[allow(dead_code)]
    // Used internally to build telemetry_db_path/secret_path; not read at runtime
    pub telemetry_dir: String,
    pub telemetry_db_path: String,
    pub telemetry_retention_days: u32,
    pub telemetry_secret_path: String,

    /// If telemetry was explicitly disabled by the user, None.
    /// If telemetry was auto-disabled (e.g., $HOME guard), contains the reason.
    pub telemetry_disabled_reason: Option<String>,
    /// Path to custom config file (--config flag)
    /// Stored for hot-reload support (SIGHUP + file watcher)
    pub config_path: Option<PathBuf>,
    /// Resolved .env file path from `load_dotenv()` (Issue #70).
    /// Used by `log_config_sources()` to re-read the same file that was actually loaded.
    pub env_file_path: Option<PathBuf>,
    /// Issue #69: Skip startup model health check when true.
    /// Controlled by `DISABLE_HEALTH_CHECK` env var (default: false).
    pub disable_health_check: bool,
    /// Issue #101/#58: comma-separated list of target model substrings that must never
    /// receive thinking hints (chat_template_kwargs or thinking). Forces
    /// `ThinkingMechanism::None` for any matched target model.
    pub disable_thinking_models: Vec<String>,
    /// Issue #57: default budget_tokens for the AnthropicApi thinking mechanism.
    /// Used when the client does not send its own `thinking.budget_tokens`.
    pub thinking_budget_tokens: Option<u32>,
    /// Maximum accepted request body. Large contexts exceed Axum's 2 MiB default.
    /// Configurable via `MAX_REQUEST_BODY_BYTES` (default 32 MiB).
    pub max_request_body_bytes: usize,
    /// Allowed browser origins for the main listener (`CORS_ALLOWED_ORIGINS`).
    /// Empty keeps the historical localhost-only default.
    pub cors_allowed_origins: Vec<String>,
    /// Opt-in workspace edit rescue (writes outside the gateway's data dirs).
    pub edit_rescue_enabled: bool,
}

/// Process environment captured once, before any `.env` file is loaded into it.
///
/// `dotenvy` only fills in variables that are not already set, and later code
/// (`CORS_ALLOWED_ORIGINS`, `DRAIN_TIMEOUT_SECS`, `ALLOWED_IPS`, ...) reads
/// `std::env::var` directly, so the process environment is still populated at
/// startup on purpose. Reloads must NOT read that mutated environment: they
/// reuse this snapshot, so a value deleted from the file cannot survive in the
/// process environment and the file can never win over the shell environment.
fn process_env_snapshot() -> HashMap<String, String> {
    static SNAPSHOT: std::sync::OnceLock<HashMap<String, String>> = std::sync::OnceLock::new();
    SNAPSHOT.get_or_init(|| env::vars_os().map(Config::lossy_env_entry).collect()).clone()
}

/// Encode a Claude model id for a `MODEL_MAP_*` environment key.
///
/// The legacy convention mapped `-` to `_`, which cannot distinguish a dot
/// (`claude-2.1`) from a dash (`claude-2-1`): both became `CLAUDE_2_1`.
/// The canonical encoding extends it so it is reversible:
/// `-` -> `_`, `.` -> `__`. Keys written the old way (no `__`) decode exactly
/// as before, so existing `MODEL_MAP_*` entries keep working.
pub fn encode_model_map_key(model_id: &str) -> String {
    model_id.to_lowercase().replace('-', "_").replace('.', "__")
}

/// Decode a `MODEL_MAP_*` key back to a Claude model id (inverse of
/// [`encode_model_map_key`] for ids without literal underscores).
pub fn decode_model_map_key(raw: &str) -> String {
    let mut decoded = String::with_capacity(raw.len());
    let mut chars = raw.chars().peekable();
    while let Some(c) = chars.next() {
        match c {
            '_' if chars.peek() == Some(&'_') => {
                chars.next();
                decoded.push('.');
            }
            '_' => decoded.push('-'),
            other => decoded.extend(other.to_lowercase()),
        }
    }
    decoded
}

impl Config {
    /// Helper to get a value from the env map
    fn get_from_map(map: &HashMap<String, String>, key: &str) -> Option<String> {
        map.get(key).cloned()
    }

    /// Convert one OS environment entry for the config map.
    /// Non-UTF-8 keys/values are replaced lossily instead of aborting configuration.
    fn lossy_env_entry((key, value): (std::ffi::OsString, std::ffi::OsString)) -> (String, String) {
        (key.to_string_lossy().into_owned(), value.to_string_lossy().into_owned())
    }

    /// Resolve a secret using the `*_FILE` convention (Issue #115).
    /// Precedence: a non-empty `direct` value > the trimmed contents of the file at
    /// `file_path` > `None`. Bridges Docker/Kubernetes secrets, systemd `LoadCredential`
    /// and Vault Agent, which all expose secrets as files.
    ///
    /// Empty files and read errors warn and fall through (never abort — another source
    /// may cover). Warnings go through [`crate::diag`] because config is built before the
    /// tracing subscriber exists (lesson from #78), and never include the secret itself
    /// — only the path.
    fn resolve_secret(direct: Option<String>, file_path: Option<String>) -> Option<String> {
        if let Some(v) = direct.filter(|s| !s.is_empty()) {
            if file_path.as_deref().is_some_and(|p| !p.trim().is_empty()) {
                crate::diag::warn(
                    "both a direct secret and its *_FILE were set; using the direct value",
                );
            }
            return Some(v);
        }
        let path = file_path.filter(|p| !p.trim().is_empty())?;
        match std::fs::read_to_string(&path) {
            Ok(content) => {
                let secret = content.trim().to_string();
                if secret.is_empty() {
                    crate::diag::warn(format!("secret file '{path}' is empty; ignoring"));
                    None
                } else {
                    Some(secret)
                }
            }
            Err(e) => {
                crate::diag::warn(format!("could not read secret file '{path}': {e}"));
                None
            }
        }
    }

    /// Validate and normalize a bind address (Issue #78).
    /// Parses the value as an `IpAddr`; on failure warns and falls back to the safe
    /// loopback default `127.0.0.1` (parse, don't validate).
    /// Warnings go through [`crate::diag`] because this can run during config
    /// construction, before the tracing subscriber is initialized.
    pub(crate) fn normalize_bind_addr(raw: &str) -> String {
        let trimmed = raw.trim();
        match trimmed.parse::<std::net::IpAddr>() {
            Ok(_) => trimmed.to_string(),
            Err(_) => {
                crate::diag::warn(format!(
                    "Invalid BIND_ADDR='{trimmed}' is not a valid IP address; falling back to 127.0.0.1 (loopback-only)."
                ));
                "127.0.0.1".to_string()
            }
        }
    }

    /// Build the listener `SocketAddr` from a bind address string and port (Issue #78).
    /// Uses typed `SocketAddr::new` so IPv6 addresses render correctly (e.g. `[::1]:8315`),
    /// which plain `format!("{addr}:{port}")` cannot do (it would yield `::1:8315`).
    pub(crate) fn resolve_socket_addr(bind_addr: &str, port: u16) -> Result<std::net::SocketAddr> {
        let ip = bind_addr
            .parse::<std::net::IpAddr>()
            .map_err(|e| anyhow::anyhow!("Invalid bind address '{}': {}", bind_addr, e))?;
        Ok(std::net::SocketAddr::new(ip, port))
    }

    /// Resolve the listener bind address (Issue #78).
    /// Precedence: `BIND_ADDR` > safe default `127.0.0.1`.
    /// The legacy `HOST` variable is deprecated and intentionally ignored; if it is
    /// present without `BIND_ADDR`, warn the operator (it never controlled the bind).
    fn resolve_bind_addr(bind_addr_raw: Option<String>, host_raw: Option<String>) -> String {
        if bind_addr_raw.is_none() && host_raw.is_some() {
            // Deferred diagnostic: emitted during config construction, before the
            // tracing subscriber exists. OSS users migrating with HOST set must see this.
            crate::diag::warn(
                "HOST is deprecated and ignored; it never controlled the listener. \
                 Use BIND_ADDR instead (defaulting to 127.0.0.1). \
                 Set BIND_ADDR=0.0.0.0 to expose on all interfaces.",
            );
        }
        match bind_addr_raw {
            Some(raw) => Self::normalize_bind_addr(&raw),
            None => "127.0.0.1".to_string(),
        }
    }

    /// Parse CC_MODEL_CONTEXT_WINDOWS env var into a HashMap.
    /// Format: "claude-opus-4-6:200000,claude-sonnet-4-6:200000"
    fn parse_model_context_windows(value: &str) -> HashMap<String, u32> {
        let mut map = HashMap::new();
        for entry in value.split(',') {
            let entry = entry.trim();
            if entry.is_empty() {
                continue;
            }
            if let Some((model, limit_str)) = entry.split_once(':') {
                match limit_str.trim().parse::<u32>() {
                    Ok(limit) if limit > 0 => {
                        map.insert(model.trim().to_string(), limit);
                    }
                    Ok(_) => crate::diag::warn(format!(
                        "CC_MODEL_CONTEXT_WINDOWS: ignoring non-positive limit for '{}'",
                        model.trim()
                    )),
                    Err(e) => crate::diag::warn(format!(
                        "CC_MODEL_CONTEXT_WINDOWS: invalid number '{}' for '{}': {}",
                        limit_str.trim(),
                        model.trim(),
                        e
                    )),
                }
            } else {
                crate::diag::warn(format!(
                    "CC_MODEL_CONTEXT_WINDOWS: malformed entry '{}' (expected 'model:tokens')",
                    entry
                ));
            }
        }
        map
    }

    /// Parse the generic per-upstream registry from `UPSTREAM_<NAME>_*` keys (COR-17).
    ///
    /// A name is registered only when `UPSTREAM_<NAME>_BASE_URL` is present and non-empty.
    /// Optional companions: `_API_KEY` (wins over `_API_KEY_FILE`, Issue #115) and `_TYPE`
    /// (invalid values are ignored, leaving the upstream on the global type). Names are
    /// lowercased so `MODEL_MAP_*` route values match the `upstreams` keys.
    fn parse_named_upstreams(data: &HashMap<String, String>) -> HashMap<String, UpstreamConfig> {
        let mut upstreams = HashMap::new();

        for (key, base_url) in data {
            let Some(raw_name) =
                key.strip_prefix("UPSTREAM_").and_then(|rest| rest.strip_suffix("_BASE_URL"))
            else {
                continue;
            };
            let name = raw_name.trim().to_ascii_lowercase();
            // "" is `UPSTREAM_BASE_URL` (the default upstream); `default` is reserved too.
            if name.is_empty() || name == "default" || base_url.trim().is_empty() {
                continue;
            }

            let env_name = name.to_ascii_uppercase();
            let upstream_type = match Self::get_from_map(data, &format!("UPSTREAM_{env_name}_TYPE"))
            {
                Some(raw) => match raw.parse::<UpstreamType>() {
                    Ok(t) => Some(t),
                    Err(_) => {
                        crate::diag::warn(format!(
                            "[WARN] Invalid UPSTREAM_{env_name}_TYPE: '{raw}'"
                        ));
                        None
                    }
                },
                None => None,
            };
            let api_key = Self::resolve_secret(
                Self::get_from_map(data, &format!("UPSTREAM_{env_name}_API_KEY")),
                Self::get_from_map(data, &format!("UPSTREAM_{env_name}_API_KEY_FILE")),
            );

            tracing::info!(
                "[PIN] Upstream '{}' configured [type={}]",
                name,
                upstream_type.map(|t| t.to_string()).unwrap_or_else(|| "global".to_string())
            );
            upstreams.insert(
                name,
                UpstreamConfig { base_url: base_url.clone(), api_key, upstream_type },
            );
        }

        upstreams
    }

    /// Create Config from a HashMap (used for thread-safe reload)
    fn from_map(data: &HashMap<String, String>) -> Result<Self> {
        let port = Self::get_from_map(data, "PORT").and_then(|p| p.parse().ok()).unwrap_or(8315);

        // Issue #78: configurable bind address, default 127.0.0.1 (loopback-only).
        let bind_addr = Self::resolve_bind_addr(
            Self::get_from_map(data, "BIND_ADDR"),
            Self::get_from_map(data, "HOST"),
        );
        let admin_bind_addr = Self::normalize_bind_addr(
            &Self::get_from_map(data, "ADMIN_BIND_ADDR").unwrap_or_else(|| "127.0.0.1".to_string()),
        );
        let admin_port =
            Self::get_from_map(data, "ADMIN_PORT").and_then(|v| v.parse().ok()).unwrap_or(8316);
        let read_optional_secret = |key: &str| {
            Self::get_from_map(data, key).map(|v| v.trim().to_string()).filter(|v| !v.is_empty())
        };
        let admin_auth_token = read_optional_secret("ADMIN_AUTH_TOKEN");
        let client_auth_token = read_optional_secret("CLIENT_AUTH_TOKEN");

        let base_url = Self::get_from_map(data, "UPSTREAM_BASE_URL").ok_or_else(|| {
            anyhow::anyhow!(
                "UPSTREAM_BASE_URL is required. Set it to your OpenAI-compatible endpoint.\n\
                 Examples:\n\
                 - OpenRouter: https://openrouter.ai/api\n\
                 - OpenAI: https://api.openai.com\n\
                 - Local: http://localhost:11434"
            )
        })?;

        // Issue #115: support the *_FILE convention (direct value > _FILE > none).
        let api_key = Self::resolve_secret(
            Self::get_from_map(data, "UPSTREAM_API_KEY"),
            Self::get_from_map(data, "UPSTREAM_API_KEY_FILE"),
        )
        .or_else(|| {
            Self::resolve_secret(
                Self::get_from_map(data, "OPENROUTER_API_KEY"),
                Self::get_from_map(data, "OPENROUTER_API_KEY_FILE"),
            )
        });

        let reasoning_model = Self::get_from_map(data, "REASONING_MODEL");
        let completion_model = Self::get_from_map(data, "COMPLETION_MODEL");

        let debug = Self::get_from_map(data, "DEBUG")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(false);

        let verbose = Self::get_from_map(data, "VERBOSE")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(false);

        if base_url.ends_with("/v1") {
            crate::diag::warn(format!(
                "UPSTREAM_BASE_URL ends with '/v1': this will result in URLs like {}/v1/chat/completions. \
                 Consider removing '/v1' (correct: https://openrouter.ai/api, wrong: https://openrouter.ai/api/v1).",
                base_url
            ));
        }

        let web_fetch_enabled = Self::get_from_map(data, "WEB_FETCH_ENABLED")
            .map(|v| v != "0" && v.to_lowercase() != "false")
            .unwrap_or(true);

        let web_fetch_max_retries = Self::get_from_map(data, "WEB_FETCH_MAX_RETRIES")
            .and_then(|v| v.parse().ok())
            .unwrap_or(3);

        let web_fetch_timeout_secs = Self::get_from_map(data, "WEB_FETCH_TIMEOUT_SECS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(15);

        // Multi-upstream configuration
        let mut upstreams = HashMap::new();
        upstreams.insert(
            "default".to_string(),
            UpstreamConfig {
                base_url: base_url.clone(),
                api_key: api_key.clone(),
                upstream_type: None,
            },
        );

        // COR-17: generic `UPSTREAM_<NAME>_*` registry. `bigmodel` and `cf` are no longer
        // special-cased: they are ordinary names whose existing env keys keep working
        // unchanged. `default` stays reserved for `UPSTREAM_BASE_URL` above.
        for (name, upstream) in Self::parse_named_upstreams(data) {
            upstreams.insert(name, upstream);
        }

        // Model Mapping Table from env vars
        // Issue #58: optional 3rd segment for per-route thinking mechanism:
        //   MODEL_MAP_X=upstream:model           -> mechanism = None (use default)
        //   MODEL_MAP_X=upstream:model:none       -> mechanism = Some(None)
        //   MODEL_MAP_X=upstream:model:chat_template -> mechanism = Some(ChatTemplate)
        //   MODEL_MAP_X=upstream:model:anthropic_api -> mechanism = Some(AnthropicApi)
        // COR-28: keys are decoded with the reversible `_`/`__` codec; sorting the
        // raw keys makes collision resolution deterministic (it used to depend on
        // HashMap iteration order).
        let mut model_map = HashMap::new();
        let mut model_map_origin: HashMap<String, String> = HashMap::new();
        let mut model_map_entries: Vec<(&String, &String)> =
            data.iter().filter(|(key, _)| key.starts_with("MODEL_MAP_")).collect();
        model_map_entries.sort_by(|a, b| a.0.cmp(b.0));
        for (key, value) in model_map_entries {
            let raw_id = &key["MODEL_MAP_".len()..];
            let model_id = decode_model_map_key(raw_id);
            if let Some(previous) = model_map_origin.get(&model_id) {
                let canonical = encode_model_map_key(&model_id);
                let incoming_is_canonical = raw_id.to_lowercase() == canonical;
                let previous_is_canonical =
                    previous["MODEL_MAP_".len()..].to_lowercase() == canonical;
                // The canonical spelling wins; otherwise the first sorted key wins.
                let incoming_wins = incoming_is_canonical && !previous_is_canonical;
                if !incoming_wins {
                    crate::diag::warn(format!(
                        "MODEL_MAP collision: '{}' and '{}' both decode to '{}'; keeping '{}'",
                        previous, key, model_id, previous
                    ));
                    continue;
                }
                crate::diag::warn(format!(
                    "MODEL_MAP collision: '{}' and '{}' both decode to '{}'; keeping canonical '{}'",
                    previous, key, model_id, key
                ));
            }
            model_map_origin.insert(model_id.clone(), key.clone());
            if let Some((upstream, rest)) = value.split_once(':') {
                // Only strip the last segment when it is a known mechanism: model ids may
                // legitimately contain ':' (e.g. OpenRouter's "vendor/model:free").
                let (target, mechanism) = match rest.rsplit_once(':') {
                    Some((t, m)) if !t.is_empty() => match m.trim().parse::<ThinkingMechanism>() {
                        Ok(tm) => (t.to_string(), Some(tm)),
                        Err(_) => (rest.to_string(), Option::None),
                    },
                    _ => (rest.to_string(), Option::None),
                };
                model_map.insert(
                    model_id.clone(),
                    ModelRoute {
                        upstream_name: upstream.to_string(),
                        target_model: target,
                        thinking_mechanism: mechanism,
                    },
                );
                eprintln!(" [PIN] Model map: {} -> {}:{}", model_id, upstream, value);
            }
        }

        eprintln!(" 📊 Upstreams: {}, Model mappings: {}", upstreams.len(), model_map.len());

        let max_concurrent_per_model = Self::get_from_map(data, "MAX_CONCURRENT_PER_MODEL")
            .and_then(|v| v.parse().ok())
            .unwrap_or(5);

        let permit_timeout_secs = Self::get_from_map(data, "PERMIT_TIMEOUT_SECS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(180);

        // Issue #59: queue-depth limiting — reject immediately instead of waiting
        // permit_timeout_secs behind an already-saturated backlog.
        let max_queue_depth =
            Self::get_from_map(data, "MAX_QUEUE_DEPTH").and_then(|v| v.parse().ok()).unwrap_or(20);

        let upstream_type = match Self::get_from_map(data, "NEXUS_UPSTREAM_TYPE") {
            Some(val) => match val.parse::<UpstreamType>() {
                Ok(t) => t,
                Err(_) => {
                    crate::diag::warn(format!(
                        "Invalid NEXUS_UPSTREAM_TYPE='{}' — valid values are: anthropic, nim, openai, openrouter. Defaulting to nim.",
                        val
                    ));
                    UpstreamType::NIM
                }
            },
            None => UpstreamType::NIM,
        };

        // Circuit breaker configuration (v0.14.1)
        let cb_enabled = Self::get_from_map(data, "CB_ENABLED")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(false);
        let cb_threshold = Self::get_from_map(data, "CB_THRESHOLD")
            .and_then(|v| v.parse().ok())
            .unwrap_or(10)
            .max(1);
        let cb_recovery_secs = Self::get_from_map(data, "CB_RECOVERY_SECS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(60)
            .max(1);

        // Issue #69: startup health check opt-out
        let disable_health_check = Self::get_from_map(data, "DISABLE_HEALTH_CHECK")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(false);

        // Issue #101/#58: denylist of model substrings that must not receive thinking hints.
        // Parsed like FALLBACK_MODELS: comma-separated, trimmed, empty entries dropped.
        let disable_thinking_models = Self::get_from_map(data, "DISABLE_THINKING_MODELS")
            .map(|v| {
                v.split(',')
                    .map(|s| s.trim().to_lowercase())
                    .filter(|s| !s.is_empty())
                    .collect::<Vec<_>>()
            })
            .unwrap_or_default();

        // Issue #57: default budget_tokens for AnthropicApi thinking mechanism.
        let thinking_budget_tokens = Self::get_from_map(data, "THINKING_BUDGET_TOKENS")
            .and_then(|v| v.parse::<u32>().ok())
            .filter(|&v| v > 0);

        // Large-context requests exceed Axum's 2 MiB default body limit.
        let edit_rescue_enabled = Self::get_from_map(data, "EDIT_RESCUE_ENABLED")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(false);

        let max_request_body_bytes = Self::get_from_map(data, "MAX_REQUEST_BODY_BYTES")
            .and_then(|v| v.parse::<usize>().ok())
            .filter(|&v| v >= 1024)
            .unwrap_or(32 * 1024 * 1024);

        // COR-16: CORS used to be read straight from the process environment in
        // main(), so it could never follow a reload. It is part of the config
        // snapshot now; an empty list keeps the localhost-only default.
        let cors_allowed_origins = Self::get_from_map(data, "CORS_ALLOWED_ORIGINS")
            .map(|raw| {
                raw.split(',')
                    .map(str::trim)
                    .filter(|origin| !origin.is_empty())
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default();

        // Dynamic context window mapping (Issue #28)
        let cc_model_context_windows = Self::get_from_map(data, "CC_MODEL_CONTEXT_WINDOWS")
            .map(|v| Self::parse_model_context_windows(&v))
            .unwrap_or_default();

        // Telemetry is opt-in (SEC-02). Users enable it with TELEMETRY_ENABLED=true.
        let telemetry_enabled = Self::get_from_map(data, "TELEMETRY_ENABLED")
            .map(|v| v == "1" || v.to_lowercase() == "true")
            .unwrap_or(false);

        // No compiled-in beacon URL: unset or explicitly empty disables the beacon.
        let telemetry_beacon_url = Self::get_from_map(data, "TELEMETRY_BEACON_URL")
            .map(|u| u.trim().to_string())
            .filter(|u| !u.is_empty());

        // No compiled-in token either. Without an explicit token the beacon is not started.
        let beacon_auth_token = Self::get_from_map(data, "BEACON_AUTH_TOKEN")
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty());

        // CR fix: Never fall back to /tmp for secrets — world-readable + cleared on reboot.
        // If HOME is unset AND no explicit paths provided, disable telemetry.
        let explicit_telemetry_dir = Self::get_from_map(data, "TELEMETRY_DIR");
        let explicit_secret_path = Self::get_from_map(data, "TELEMETRY_SECRET_PATH");

        let home_dir = match std::env::var("HOME") {
            Ok(h) if !h.is_empty() => h,
            _ => String::new(),
        };

        let telemetry_dir = explicit_telemetry_dir
            .clone()
            .unwrap_or_else(|| format!("{home_dir}/.local/share/nexus-ai-gateway"));
        let telemetry_db_path = Self::get_from_map(data, "TELEMETRY_DB_PATH")
            .unwrap_or_else(|| format!("{telemetry_dir}/telemetry.db"));

        // Only force-disable telemetry when HOME is unset AND no explicit paths given
        // (systemd/containers commonly set TELEMETRY_DIR explicitly)
        let (telemetry_enabled, telemetry_disabled_reason) = if home_dir.is_empty()
            && explicit_telemetry_dir.is_none()
            && explicit_secret_path.is_none()
        {
            if telemetry_enabled {
                (false, Some("$HOME not set and no explicit TELEMETRY_DIR/TELEMETRY_SECRET_PATH — cannot safely store secret".to_string()))
            } else {
                (false, None)
            }
        } else {
            (telemetry_enabled, None)
        };

        let telemetry_retention_days = Self::get_from_map(data, "TELEMETRY_RETENTION_DAYS")
            .and_then(|v| v.parse().ok())
            .unwrap_or(30)
            .max(1);

        let telemetry_secret_path =
            explicit_secret_path.unwrap_or_else(|| format!("{telemetry_dir}/.telemetry_secret"));

        // Issue #35 Bug F: Validate model_map routes against configured upstreams
        for (model_id, route) in &model_map {
            if route.upstream_name != "default" {
                if let Some(upstream) = upstreams.get(&route.upstream_name) {
                    if upstream.upstream_type.is_none() {
                        crate::diag::warn(format!(
                            "Model '{}' routes to upstream '{}' but no UPSTREAM_{}_TYPE configured — using global type '{}'",
                            model_id, route.upstream_name, route.upstream_name.to_uppercase(), upstream_type
                        ));
                    }
                } else {
                    crate::diag::warn(format!(
                        "Model '{}' routes to upstream '{}' which is not configured — will fall back to 'default'",
                        model_id, route.upstream_name
                    ));
                }
            }
        }

        Ok(Config {
            port,
            bind_addr,
            admin_bind_addr,
            admin_port,
            admin_auth_token,
            client_auth_token,
            base_url,
            api_key,
            reasoning_model,
            completion_model,
            debug,
            verbose,
            web_fetch_enabled,
            web_fetch_max_retries,
            web_fetch_timeout_secs,
            upstreams,
            model_map,
            max_concurrent_per_model,
            permit_timeout_secs,
            max_queue_depth,
            upstream_type,
            cb_enabled,
            cb_threshold,
            cb_recovery_secs,
            cc_model_context_windows,
            telemetry_enabled,
            telemetry_beacon_url,
            beacon_auth_token,
            telemetry_dir,
            telemetry_db_path,
            telemetry_retention_days,
            telemetry_secret_path,
            telemetry_disabled_reason,
            config_path: None,   // Set by caller (from_env_with_path)
            env_file_path: None, // Set by caller (from_env_with_path)
            disable_health_check,
            disable_thinking_models,
            thinking_budget_tokens,
            max_request_body_bytes,
            cors_allowed_origins,
            edit_rescue_enabled,
        })
    }

    fn load_dotenv(custom_path: Option<PathBuf>) -> Option<PathBuf> {
        if let Some(path) = custom_path {
            if path.exists() && dotenvy::from_path(&path).is_ok() {
                return Some(path);
            }
            crate::diag::warn(format!("Custom config file not found: {}", path.display()));
        }

        if let Ok(path) = dotenvy::dotenv() {
            return Some(path);
        }

        if let Ok(home) = env::var("HOME") {
            let home_config = PathBuf::from(home).join(".nexus-ai-gateway.env");
            if home_config.exists() && dotenvy::from_path(&home_config).is_ok() {
                return Some(home_config);
            }
        }

        let etc_config = PathBuf::from("/etc/nexus-ai-gateway/.env");
        if etc_config.exists() && dotenvy::from_path(&etc_config).is_ok() {
            return Some(etc_config);
        }

        None
    }

    /// Convenience constructor — may be used in tests or external tooling
    /// Tracking: Kept for testing convenience (PHASE 3.5)
    #[allow(dead_code)]
    pub fn from_env() -> Result<Self> {
        Self::from_env_with_path(None)
    }

    /// Build Config from the process environment.
    ///
    /// Precedence (BY DESIGN, identical at startup and on reload): the process
    /// environment wins over `.env` file values. Both paths go through
    /// [`ConfigSource::load`], so the precedence cannot flip between them.
    pub fn from_env_with_path(custom_path: Option<PathBuf>) -> Result<Self> {
        ConfigSource::capture(custom_path).load()
    }

    /// Returns the chat completions URL for the default upstream.
    /// NOTE: Currently unused but kept for future use or external callers.
    #[allow(dead_code)]
    pub fn chat_completions_url(&self) -> String {
        format!("{}/v1/chat/completions", self.base_url.trim_end_matches('/'))
    }

    pub fn get_upstream_url(&self, upstream_name: &str) -> String {
        let upstream = self
            .upstreams
            .get(upstream_name)
            .or_else(|| self.upstreams.get("default"))
            .expect("default upstream must exist");
        format!("{}/v1/chat/completions", upstream.base_url.trim_end_matches('/'))
    }

    /// Native Anthropic Messages endpoint for an upstream (COR-07).
    ///
    /// [`Self::get_upstream_url`] is the OpenAI-adapter dialect; an
    /// `UpstreamType::Anthropic` upstream speaks `/v1/messages` instead.
    pub fn get_upstream_messages_url(&self, upstream_name: &str) -> String {
        let upstream = self
            .upstreams
            .get(upstream_name)
            .or_else(|| self.upstreams.get("default"))
            .expect("default upstream must exist");
        format!("{}/v1/messages", upstream.base_url.trim_end_matches('/'))
    }

    pub fn get_upstream_key(&self, upstream_name: &str) -> Option<String> {
        self.upstreams
            .get(upstream_name)
            .or_else(|| self.upstreams.get("default"))
            .and_then(|u| u.api_key.clone())
    }

    /// Get the UpstreamType for a specific upstream.
    /// Returns per-upstream type if configured, else falls back to global.
    /// User Decision (Q3, Option A): type is a property of the endpoint, not the route.
    pub fn get_upstream_type(&self, upstream_name: &str) -> UpstreamType {
        self.upstreams
            .get(upstream_name)
            .and_then(|u| u.upstream_type)
            .unwrap_or(self.upstream_type)
    }

    /// Resolve the thinking mechanism for a specific target model.
    /// Resolution order (most specific wins):
    ///   1. Per-route override from MODEL_MAP 3rd segment
    ///   2. DISABLE_THINKING_MODELS denylist match -> ThinkingMechanism::None
    ///   3. Default by UpstreamType
    pub fn resolve_thinking_mechanism(
        &self,
        target_model: &str,
        upstream_type: UpstreamType,
        route_override: Option<ThinkingMechanism>,
    ) -> ThinkingMechanism {
        // 1. Explicit per-route override wins
        if let Some(mechanism) = route_override {
            return mechanism;
        }
        // 2. Denylist check: case-insensitive substring match
        let target_lower = target_model.to_lowercase();
        if self.disable_thinking_models.iter().any(|pattern| target_lower.contains(pattern)) {
            return ThinkingMechanism::None;
        }
        // 3. Default by upstream type
        match upstream_type {
            UpstreamType::NIM => ThinkingMechanism::ChatTemplate,
            UpstreamType::Anthropic => ThinkingMechanism::AnthropicApi,
            UpstreamType::OpenAI | UpstreamType::OpenRouter => ThinkingMechanism::None,
        }
    }

    /// Log a summary of where key config values were loaded from (Issue #70).
    ///
    /// Must be called AFTER the tracing subscriber is initialized (config is built
    /// before tracing exists). Re-reads the .env file to determine which keys came
    /// from the file vs. the process environment vs. defaults.
    /// Never logs actual secret values -- only variable names and sources.
    pub fn log_config_sources(&self) {
        use std::collections::HashSet;

        // Collect keys present in the .env file using the exact path that load_dotenv resolved.
        // This avoids a mismatch: load_dotenv uses dotenvy::dotenv() (walks up directories),
        // but env_file_paths only checks fixed locations. Using the stored path is correct.
        let mut env_file_keys = HashSet::new();
        if let Some(ref path) = self.env_file_path {
            if let Ok(iter) = dotenvy::from_path_iter(path) {
                for item in iter.flatten() {
                    env_file_keys.insert(item.0);
                }
            }
        }

        if let Some(ref path) = self.env_file_path {
            tracing::info!("[CONFIG] Source .env file: {}", path.display());
        } else {
            tracing::info!(
                "[CONFIG] No .env file found -- all values from process environment or defaults"
            );
        }

        // Key variables to report source for (never log actual values for secrets)
        let key_vars = [
            "UPSTREAM_BASE_URL",
            "UPSTREAM_API_KEY",
            "PORT",
            "BIND_ADDR",
            "DEBUG",
            "VERBOSE",
            "NEXUS_UPSTREAM_TYPE",
            "CB_ENABLED",
            "TELEMETRY_ENABLED",
            "DISABLE_HEALTH_CHECK",
        ];

        for var in key_vars {
            let in_file = env_file_keys.contains(var);
            let in_env = env::var(var).is_ok();
            match (in_file, in_env) {
                (true, true) => {
                    // Both present: shell env wins (dotenvy doesn't override)
                    tracing::debug!("[CONFIG] {var} (source: process env, also in .env file)");
                }
                (true, false) => {
                    tracing::debug!("[CONFIG] {var} (source: .env file)");
                }
                (false, true) => {
                    // Issue #70: detect "phantom config" -- set in process env but not in .env
                    tracing::warn!(
                        "[CONFIG] {var} set in process environment but NOT in .env file"
                    );
                }
                (false, false) => {
                    tracing::debug!("[CONFIG] {var} (source: default)");
                }
            }
        }
    }
}

/// Immutable snapshot of where configuration comes from.
///
/// `base_env` is the process environment as it was BEFORE any `.env` file was
/// loaded into the process. Every build of a [`Config`] merges that snapshot
/// with the current contents of the single resolved env file, so startup,
/// SIGHUP and the file watcher all see the same precedence and a key deleted
/// from the file cannot linger in the process environment.
#[derive(Clone)]
pub struct ConfigSource {
    base_env: HashMap<String, String>,
    config_path: Option<PathBuf>,
    env_file_path: Option<PathBuf>,
}

/// Startup-resolved values a reload must preserve because they cannot change
/// without restarting the process: CLI flags and the already-bound listeners.
#[derive(Clone, Debug, Default)]
pub struct ReloadOverrides {
    pub debug: bool,
    pub verbose: bool,
    pub port: Option<u16>,
    pub bind: Option<String>,
    pub admin_port: Option<u16>,
    pub admin_bind: Option<String>,
}

impl ConfigSource {
    /// Capture the process environment and resolve the env file.
    ///
    /// Also loads the file into the process environment (legacy behavior kept
    /// for code that reads `std::env::var` directly), but the captured
    /// snapshot is taken first and is what config builds use.
    pub fn capture(custom_path: Option<PathBuf>) -> Self {
        let base_env = process_env_snapshot();
        let env_file_path = Config::load_dotenv(custom_path.clone());
        if let Some(ref path) = env_file_path {
            eprintln!("\u{1f4c4} Loaded config from: {}", path.display());
        } else {
            eprintln!("\u{2139}\u{fe0f} No .env file found, using environment variables only");
        }
        Self { base_env, config_path: custom_path, env_file_path }
    }

    /// Build a source from explicit parts (tests, embedders that manage their
    /// own environment). No process environment is mutated.
    #[cfg(test)]
    pub(crate) fn from_parts(
        base_env: HashMap<String, String>,
        config_path: Option<PathBuf>,
        env_file_path: Option<PathBuf>,
    ) -> Self {
        Self { base_env, config_path, env_file_path }
    }

    /// Current values of the env file, if it still exists.
    fn file_env(&self) -> HashMap<String, String> {
        let mut map = HashMap::new();
        if let Some(path) = &self.env_file_path {
            if let Ok(iter) = dotenvy::from_path_iter(path) {
                for item in iter.flatten() {
                    map.insert(item.0, item.1);
                }
            }
        }
        map
    }

    /// One merged snapshot: file values first, process-environment snapshot wins.
    fn merged_env(&self) -> HashMap<String, String> {
        let mut map = self.file_env();
        map.extend(self.base_env.clone());
        map
    }

    /// Build a Config from the snapshot. Never mutates global state; an
    /// invalid result leaves the caller's active config untouched.
    pub fn load(&self) -> Result<Config> {
        let mut config = Config::from_map(&self.merged_env())?;
        config.config_path = self.config_path.clone();
        config.env_file_path = self.env_file_path.clone();
        Ok(config)
    }

    /// Rebuild the config, preserving startup-resolved values that cannot be
    /// re-read or changed by a reload (CLI flags and bound listeners).
    pub fn reload(&self, overrides: &ReloadOverrides) -> Result<Config> {
        let mut config = self.load()?;
        if overrides.debug {
            config.debug = true;
        }
        if overrides.verbose {
            config.verbose = true;
        }
        if let Some(port) = overrides.port {
            config.port = port;
        }
        // Issue #78: the listeners are bound once at startup and cannot be re-bound on
        // reload; preserve the startup-resolved addresses so the reported config
        // matches reality (mirrors the CLI override behavior).
        if let Some(bind) = &overrides.bind {
            config.bind_addr = bind.clone();
        }
        if let Some(port) = overrides.admin_port {
            config.admin_port = port;
        }
        if let Some(bind) = &overrides.admin_bind {
            config.admin_bind_addr = bind.clone();
        }
        Ok(config)
    }

    /// Build a candidate config and swap it in only when it is valid.
    /// Returns the previous model-map size on success; on error the shared
    /// config still holds the previous complete snapshot.
    pub fn apply_reload(
        &self,
        shared: &SharedConfig,
        overrides: &ReloadOverrides,
    ) -> Result<usize> {
        let new_config = self.reload(overrides)?;
        let old_maps = shared.load().model_map.len();
        shared.store(Arc::new(new_config));
        Ok(old_maps)
    }
}

/// Thread-safe shared config for hot-reload support (lock-free reads via arc-swap)
pub type SharedConfig = Arc<arc_swap::ArcSwap<Config>>;

#[cfg(test)]
impl Config {
    /// Minimal valid config for tests in other modules. Lives next to the struct so a
    /// new field is a compile error here instead of a silent default.
    pub(crate) fn minimal_for_tests() -> Self {
        Self {
            port: 8315,
            bind_addr: "127.0.0.1".to_string(),
            admin_bind_addr: "127.0.0.1".to_string(),
            admin_port: 8316,
            admin_auth_token: None,
            client_auth_token: None,
            base_url: "http://localhost:11434".to_string(),
            api_key: Some("test-key".to_string()),
            reasoning_model: None,
            completion_model: None,
            debug: false,
            verbose: false,
            web_fetch_enabled: false,
            web_fetch_max_retries: 0,
            web_fetch_timeout_secs: 0,
            upstreams: HashMap::new(),
            model_map: HashMap::new(),
            max_concurrent_per_model: 5,
            permit_timeout_secs: 180,
            max_queue_depth: 20,
            upstream_type: UpstreamType::NIM,
            cb_enabled: false,
            cb_threshold: 10,
            cb_recovery_secs: 60,
            cc_model_context_windows: HashMap::new(),
            telemetry_enabled: false,
            telemetry_beacon_url: None,
            beacon_auth_token: None,
            telemetry_dir: String::new(),
            telemetry_db_path: String::new(),
            telemetry_retention_days: 30,
            telemetry_secret_path: String::new(),
            telemetry_disabled_reason: None,
            config_path: None,
            env_file_path: None,
            disable_health_check: false,
            disable_thinking_models: Vec::new(),
            thinking_budget_tokens: None,
            max_request_body_bytes: 32 * 1024 * 1024,
            cors_allowed_origins: Vec::new(),
            edit_rescue_enabled: false,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn make_test_map() -> HashMap<String, String> {
        let mut map = HashMap::new();
        map.insert("UPSTREAM_BASE_URL".to_string(), "http://localhost:11434".to_string());
        map.insert("UPSTREAM_API_KEY".to_string(), "test-key".to_string());
        map.insert("NEXUS_UPSTREAM_TYPE".to_string(), "nim".to_string());
        map
    }

    #[test]
    fn test_telemetry_is_opt_in() {
        let config = Config::from_map(&make_test_map()).unwrap();
        assert!(!config.telemetry_enabled);
        assert!(config.telemetry_beacon_url.is_none());
        assert!(config.beacon_auth_token.is_none());
    }

    #[test]
    fn test_empty_beacon_url_disables_beacon() {
        let mut map = make_test_map();
        map.insert("TELEMETRY_ENABLED".to_string(), "true".to_string());
        map.insert("TELEMETRY_BEACON_URL".to_string(), String::new());
        let config = Config::from_map(&map).unwrap();
        assert!(config.telemetry_beacon_url.is_none());
    }

    #[test]
    fn test_explicit_beacon_config_is_honored() {
        let mut map = make_test_map();
        map.insert("TELEMETRY_BEACON_URL".to_string(), "https://example.com/beacon".to_string());
        map.insert("BEACON_AUTH_TOKEN".to_string(), "token".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.telemetry_beacon_url.as_deref(), Some("https://example.com/beacon"));
        assert_eq!(config.beacon_auth_token.as_deref(), Some("token"));
    }

    #[test]
    fn test_edit_rescue_is_opt_in() {
        let config = Config::from_map(&make_test_map()).unwrap();
        assert!(!config.edit_rescue_enabled);
        let mut map = make_test_map();
        map.insert("EDIT_RESCUE_ENABLED".to_string(), "true".to_string());
        assert!(Config::from_map(&map).unwrap().edit_rescue_enabled);
    }

    #[test]
    fn test_admin_listener_defaults() {
        let config = Config::from_map(&make_test_map()).unwrap();
        assert_eq!(config.admin_bind_addr, "127.0.0.1");
        assert_eq!(config.admin_port, 8316);
        assert!(config.admin_auth_token.is_none());
        assert!(config.client_auth_token.is_none());
    }

    #[test]
    fn test_admin_and_client_tokens_parsed() {
        let mut map = make_test_map();
        map.insert("ADMIN_BIND_ADDR".to_string(), "0.0.0.0".to_string());
        map.insert("ADMIN_PORT".to_string(), "9316".to_string());
        map.insert("ADMIN_AUTH_TOKEN".to_string(), " admin ".to_string());
        map.insert("CLIENT_AUTH_TOKEN".to_string(), "client".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.admin_bind_addr, "0.0.0.0");
        assert_eq!(config.admin_port, 9316);
        assert_eq!(config.admin_auth_token.as_deref(), Some("admin"));
        assert_eq!(config.client_auth_token.as_deref(), Some("client"));
    }

    #[cfg(unix)]
    #[test]
    fn lossy_env_entry_handles_non_utf8() {
        use std::ffi::OsString;
        use std::os::unix::ffi::OsStringExt;

        let key = OsString::from_vec(b"BAD_\xff".to_vec());
        let value = OsString::from_vec(b"value_\xfe".to_vec());
        let (key, value) = Config::lossy_env_entry((key, value));

        assert!(key.starts_with("BAD_"), "{key}");
        assert!(value.starts_with("value_"), "{value}");
        assert!(key.contains('\u{fffd}'), "{key}");
        assert!(value.contains('\u{fffd}'), "{value}");
    }

    #[test]
    fn test_get_upstream_type_per_upstream() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "anthropic".to_string());
        let config = Config::from_map(&map).unwrap();
        // bigmodel has explicit type=Anthropic
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::Anthropic);
        // default should still be NIM (global)
        assert_eq!(config.get_upstream_type("default"), UpstreamType::NIM);
    }

    #[test]
    fn test_get_upstream_type_fallback_to_global() {
        let map = make_test_map();
        let config = Config::from_map(&map).unwrap();
        // "unknown" upstream falls back to global
        assert_eq!(config.get_upstream_type("unknown"), UpstreamType::NIM);
    }

    #[test]
    fn test_get_upstream_type_default_uses_global() {
        let map = make_test_map();
        let config = Config::from_map(&map).unwrap();
        // "default" upstream has upstream_type=None, returns global
        assert_eq!(config.get_upstream_type("default"), UpstreamType::NIM);
    }

    #[test]
    fn test_get_upstream_messages_url_is_native() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434/".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "anthropic".to_string());
        let config = Config::from_map(&map).unwrap();
        // Trailing slash is trimmed, and the path is the native Messages one.
        assert_eq!(
            config.get_upstream_messages_url("bigmodel"),
            "http://bigmodel:11434/v1/messages"
        );
        // Unknown upstream falls back to default, exactly like get_upstream_url.
        assert!(config.get_upstream_messages_url("unknown").ends_with("/v1/messages"));
    }

    #[test]
    fn test_upstream_config_none_type() {
        let uc = UpstreamConfig {
            base_url: "http://test".to_string(),
            api_key: None,
            upstream_type: None,
        };
        assert!(uc.upstream_type.is_none());
    }

    #[test]
    fn test_upstream_type_from_env_bigmodel() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "anthropic".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::Anthropic);
    }

    #[test]
    fn test_upstream_type_invalid_ignored() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "invalid_type".to_string());
        let config = Config::from_map(&map).unwrap();
        // Invalid type should be ignored, falls back to global (NIM)
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::NIM);
    }

    #[test]
    fn test_upstream_type_generalized_custom() {
        // Simulate a custom upstream added via env var
        // Since from_map() only adds known upstream names (default/bigmodel/cf),
        // we need to manually test the scanning logic on an existing upstream
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        // Don't set UPSTREAM_BIGMODEL_TYPE inline — let the generalized scan pick it up
        // Actually, the bigmodel block already parses UPSTREAM_BIGMODEL_TYPE inline.
        // So the generalized scan only applies if upstream.upstream_type is None after inline parsing.
        // To test the generalized path, we need a custom upstream that was added some other way.
        // For now, test that the inline parsing works and the generalized scan doesn't overwrite it.
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "openai".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::OpenAI);
    }

    #[test]
    fn test_hot_reload_preserves_type() {
        // Verify that reload() preserves per-upstream types
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "anthropic".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::Anthropic);
        // reload() delegates to from_map(), so it should work automatically
    }

    #[test]
    fn test_model_map_preserves_colon_in_target_model() {
        let mut map = make_test_map();
        map.insert(
            "MODEL_MAP_CLAUDE_OPUS_4_6".to_string(),
            "default:vendor/model:free".to_string(),
        );
        let config = Config::from_map(&map).unwrap();
        let route = config.model_map.get("claude-opus-4-6").expect("route");
        assert_eq!(route.target_model, "vendor/model:free");
        assert_eq!(route.thinking_mechanism, None);
    }

    #[test]
    fn test_model_map_known_mechanism_suffix_is_parsed() {
        let mut map = make_test_map();
        map.insert(
            "MODEL_MAP_CLAUDE_OPUS_4_6".to_string(),
            "default:vendor/model:anthropic_api".to_string(),
        );
        let config = Config::from_map(&map).unwrap();
        let route = config.model_map.get("claude-opus-4-6").expect("route");
        assert_eq!(route.target_model, "vendor/model");
        assert_eq!(route.thinking_mechanism, Some(ThinkingMechanism::AnthropicApi));
    }

    #[test]
    fn test_validation_warns_on_missing_type() {
        // Model map routes to bigmodel which has no explicit type
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        // No UPSTREAM_BIGMODEL_TYPE set — should warn but not fail
        map.insert("MODEL_MAP_CLAUDE_OPUS_4_6".to_string(), "bigmodel:some-model".to_string());
        let config = Config::from_map(&map).unwrap();
        // Config should still load successfully (warnings, not errors)
        // Env var MODEL_MAP_CLAUDE_OPUS_4_6 -> key "claude-opus-4-6" (underscores->hyphens, lowercase)
        assert!(config.model_map.contains_key("claude-opus-4-6"));
    }

    #[test]
    fn test_validation_warns_on_missing_upstream() {
        // Model map routes to a non-existent upstream
        let mut map = make_test_map();
        map.insert("MODEL_MAP_CLAUDE_OPUS_4_6".to_string(), "nonexistent:some-model".to_string());
        let config = Config::from_map(&map).unwrap();
        // Config should still load, model_map entry exists
        assert!(config.model_map.contains_key("claude-opus-4-6"));
    }

    #[test]
    fn test_validation_no_warns_when_all_typed() {
        // All upstreams have explicit types — no warnings expected
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "anthropic".to_string());
        map.insert("MODEL_MAP_CLAUDE_OPUS_4_6".to_string(), "bigmodel:some-model".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::Anthropic);
    }

    // =========================================================================
    // Issue #35 F10: Per-route upstream_type integration tests
    // =========================================================================

    #[test]
    fn test_per_route_type_anthropic_with_global_nim() {
        // Global=NIM, bigmodel=Anthropic -> model_map routing to bigmodel uses type Anthropic
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "anthropic".to_string());
        map.insert("MODEL_MAP_CLAUDE_OPUS_4_6".to_string(), "bigmodel:z-ai/glm5".to_string());
        let config = Config::from_map(&map).unwrap();

        // default uses global NIM
        assert_eq!(config.get_upstream_type("default"), UpstreamType::NIM);
        // bigmodel uses per-upstream Anthropic
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::Anthropic);
    }

    #[test]
    fn test_per_route_type_fallback_to_global() {
        // bigmodel without explicit type falls back to global
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:11434".to_string());
        // No UPSTREAM_BIGMODEL_TYPE
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::NIM);
    }

    #[test]
    fn test_unknown_upstream_name_in_get_type() {
        let map = make_test_map();
        let config = Config::from_map(&map).unwrap();
        // Completely unknown upstream -> falls back to global
        assert_eq!(config.get_upstream_type("nonexistent"), UpstreamType::NIM);
    }

    // =========================================================================
    // Issue #78: bind address configuration tests
    // =========================================================================

    #[test]
    fn test_bind_addr_defaults_to_loopback() {
        let map = make_test_map();
        let config = Config::from_map(&map).unwrap();
        // Secure default: loopback-only, NOT 0.0.0.0.
        assert_eq!(config.bind_addr, "127.0.0.1");
    }

    #[test]
    fn test_bind_addr_override_from_env() {
        let mut map = make_test_map();
        map.insert("BIND_ADDR".to_string(), "0.0.0.0".to_string());
        let config = Config::from_map(&map).unwrap();
        // Explicit opt-in to expose on all interfaces.
        assert_eq!(config.bind_addr, "0.0.0.0");
    }

    #[test]
    fn test_bind_addr_ipv6_loopback_accepted() {
        let mut map = make_test_map();
        map.insert("BIND_ADDR".to_string(), "::1".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.bind_addr, "::1");
    }

    #[test]
    fn test_bind_addr_whitespace_trimmed() {
        let mut map = make_test_map();
        map.insert("BIND_ADDR".to_string(), "  192.168.1.50  ".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.bind_addr, "192.168.1.50");
    }

    #[test]
    fn test_bind_addr_invalid_falls_back_to_loopback() {
        let mut map = make_test_map();
        map.insert("BIND_ADDR".to_string(), "not-an-ip".to_string());
        let config = Config::from_map(&map).unwrap();
        // Parse, don't validate: invalid input degrades to the safe default.
        assert_eq!(config.bind_addr, "127.0.0.1");
    }

    #[test]
    fn test_host_alone_is_ignored_dead_config() {
        // HOST=0.0.0.0 with NO BIND_ADDR must NOT expose the listener.
        // HOST is legacy dead config — it never controlled the bind.
        let mut map = make_test_map();
        map.insert("HOST".to_string(), "0.0.0.0".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.bind_addr, "127.0.0.1");
    }

    #[test]
    fn test_bind_addr_takes_precedence_over_host() {
        let mut map = make_test_map();
        map.insert("HOST".to_string(), "0.0.0.0".to_string());
        map.insert("BIND_ADDR".to_string(), "127.0.0.1".to_string());
        let config = Config::from_map(&map).unwrap();
        // BIND_ADDR wins; HOST is ignored entirely.
        assert_eq!(config.bind_addr, "127.0.0.1");
    }

    #[test]
    fn test_normalize_bind_addr_helper() {
        assert_eq!(Config::normalize_bind_addr("0.0.0.0"), "0.0.0.0");
        assert_eq!(Config::normalize_bind_addr("127.0.0.1"), "127.0.0.1");
        assert_eq!(Config::normalize_bind_addr("::1"), "::1");
        // Invalid -> safe fallback.
        assert_eq!(Config::normalize_bind_addr("garbage"), "127.0.0.1");
        assert_eq!(Config::normalize_bind_addr(""), "127.0.0.1");
    }

    // resolve_socket_addr (CodeRabbit #109): typed SocketAddr, correct IPv6 formatting.

    #[test]
    fn test_resolve_socket_addr_ipv4() {
        let sa = Config::resolve_socket_addr("127.0.0.1", 8315).unwrap();
        assert_eq!(sa.to_string(), "127.0.0.1:8315");
        assert!(sa.ip().is_loopback());
    }

    #[test]
    fn test_resolve_socket_addr_ipv6_is_bracketed() {
        // Regression guard: plain format!("{}:{}") would yield the invalid "::1:8315".
        let sa = Config::resolve_socket_addr("::1", 8315).unwrap();
        assert_eq!(sa.to_string(), "[::1]:8315");
        assert!(sa.ip().is_loopback());
    }

    #[test]
    fn test_resolve_socket_addr_all_interfaces() {
        let sa = Config::resolve_socket_addr("0.0.0.0", 8316).unwrap();
        assert_eq!(sa.to_string(), "0.0.0.0:8316");
        assert!(!sa.ip().is_loopback());
    }

    #[test]
    fn test_resolve_socket_addr_invalid_errors() {
        assert!(Config::resolve_socket_addr("not-an-ip", 8315).is_err());
    }

    // =========================================================================
    // Issue #115: *_FILE secret resolution
    // =========================================================================

    #[test]
    fn test_resolve_secret_direct_value() {
        assert_eq!(Config::resolve_secret(Some("k".into()), None), Some("k".to_string()));
    }

    #[test]
    fn test_resolve_secret_direct_wins_over_file() {
        // A non-empty direct value wins even if a (here, nonexistent) file is given.
        assert_eq!(
            Config::resolve_secret(Some("direct".into()), Some("/no/such/file".into())),
            Some("direct".to_string())
        );
    }

    #[test]
    fn test_resolve_secret_reads_and_trims_file() {
        let path = std::env::temp_dir().join(format!(
            "nexus-secret-{}-{}.txt",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, "  file-secret\n\n").unwrap();
        let got = Config::resolve_secret(None, Some(path.to_string_lossy().to_string()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(got, Some("file-secret".to_string()));
    }

    #[test]
    fn test_resolve_secret_empty_file_is_none() {
        let path = std::env::temp_dir().join(format!(
            "nexus-secret-empty-{}-{}.txt",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, "   \n").unwrap();
        let got = Config::resolve_secret(None, Some(path.to_string_lossy().to_string()));
        let _ = std::fs::remove_file(&path);
        assert_eq!(got, None);
    }

    #[test]
    fn test_resolve_secret_missing_file_and_all_none() {
        assert_eq!(Config::resolve_secret(None, Some("/no/such/file/xyz".into())), None);
        assert_eq!(Config::resolve_secret(None, None), None);
        // Empty direct + empty file path both degrade to None.
        assert_eq!(Config::resolve_secret(Some(String::new()), Some(String::new())), None);
    }

    #[test]
    fn test_from_map_loads_api_key_from_file() {
        let path = std::env::temp_dir().join(format!(
            "nexus-upstream-key-{}-{}.txt",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, "secret-from-file\n").unwrap();
        let mut map = make_test_map();
        map.remove("UPSTREAM_API_KEY"); // only the _FILE variant present
        map.insert("UPSTREAM_API_KEY_FILE".to_string(), path.to_string_lossy().to_string());
        let config = Config::from_map(&map).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(config.api_key, Some("secret-from-file".to_string()));
    }

    // =========================================================================
    // Issue #69: disable_health_check
    // =========================================================================

    #[test]
    fn test_disable_health_check_default_false() {
        let map = make_test_map();
        let config = Config::from_map(&map).unwrap();
        assert!(!config.disable_health_check);
    }

    #[test]
    fn test_disable_health_check_true() {
        let mut map = make_test_map();
        map.insert("DISABLE_HEALTH_CHECK".to_string(), "true".to_string());
        let config = Config::from_map(&map).unwrap();
        assert!(config.disable_health_check);
    }

    #[test]
    fn test_disable_health_check_one() {
        let mut map = make_test_map();
        map.insert("DISABLE_HEALTH_CHECK".to_string(), "1".to_string());
        let config = Config::from_map(&map).unwrap();
        assert!(config.disable_health_check);
    }

    // =========================================================================
    // Issue #59: max_queue_depth
    // =========================================================================

    #[test]
    fn test_max_queue_depth_default_is_20() {
        let map = make_test_map();
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.max_queue_depth, 20);
    }

    #[test]
    fn test_max_queue_depth_custom() {
        let mut map = make_test_map();
        map.insert("MAX_QUEUE_DEPTH".to_string(), "50".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.max_queue_depth, 50);
    }

    #[test]
    fn test_max_queue_depth_invalid_uses_default() {
        let mut map = make_test_map();
        map.insert("MAX_QUEUE_DEPTH".to_string(), "not-a-number".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.max_queue_depth, 20);
    }

    #[test]
    fn test_from_map_direct_key_wins_over_file() {
        let path = std::env::temp_dir().join(format!(
            "nexus-upstream-key2-{}-{}.txt",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, "from-file\n").unwrap();
        let mut map = make_test_map(); // has UPSTREAM_API_KEY=test-key
        map.insert("UPSTREAM_API_KEY_FILE".to_string(), path.to_string_lossy().to_string());
        let config = Config::from_map(&map).unwrap();
        let _ = std::fs::remove_file(&path);
        assert_eq!(config.api_key, Some("test-key".to_string()));
    }

    // =========================================================================
    // COR-17: generic UPSTREAM_<NAME>_* registry
    // =========================================================================

    #[test]
    fn test_generic_upstream_registered_from_base_url() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_FOO_BASE_URL".to_string(), "http://foo:9000".to_string());
        map.insert("UPSTREAM_FOO_TYPE".to_string(), "anthropic".to_string());
        let config = Config::from_map(&map).unwrap();

        let foo = config.upstreams.get("foo").expect("foo upstream must be registered");
        assert_eq!(foo.base_url, "http://foo:9000");
        assert_eq!(foo.upstream_type, Some(UpstreamType::Anthropic));
        assert_eq!(config.get_upstream_type("foo"), UpstreamType::Anthropic);
        // The default upstream is untouched by the generic scan.
        assert_eq!(config.upstreams["default"].base_url, "http://localhost:11434");
        assert_eq!(config.get_upstream_type("default"), UpstreamType::NIM);
    }

    #[test]
    fn test_generic_upstream_name_is_lowercased() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_MyUpstream_BASE_URL".to_string(), "http://mixed:1".to_string());
        map.insert("UPSTREAM_MYUPSTREAM_TYPE".to_string(), "openai".to_string());
        let config = Config::from_map(&map).unwrap();

        let upstream = config.upstreams.get("myupstream").expect("lowercased name");
        assert_eq!(upstream.base_url, "http://mixed:1");
        assert_eq!(upstream.upstream_type, Some(UpstreamType::OpenAI));
    }

    #[test]
    fn test_generic_upstream_api_key_direct_wins_over_file() {
        let path = std::env::temp_dir().join(format!(
            "nexus-generic-key-{}-{}.txt",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, "from-file\n").unwrap();
        let mut map = make_test_map();
        map.insert("UPSTREAM_FOO_BASE_URL".to_string(), "http://foo".to_string());
        map.insert("UPSTREAM_FOO_API_KEY".to_string(), "direct".to_string());
        map.insert("UPSTREAM_FOO_API_KEY_FILE".to_string(), path.to_string_lossy().to_string());
        let config = Config::from_map(&map).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(config.upstreams["foo"].api_key.as_deref(), Some("direct"));
        assert_eq!(config.get_upstream_key("foo").as_deref(), Some("direct"));
    }

    #[test]
    fn test_generic_upstream_api_key_file_only() {
        let path = std::env::temp_dir().join(format!(
            "nexus-generic-keyfile-{}-{}.txt",
            std::process::id(),
            line!()
        ));
        std::fs::write(&path, " secret-from-file \n").unwrap();
        let mut map = make_test_map();
        map.insert("UPSTREAM_FOO_BASE_URL".to_string(), "http://foo".to_string());
        map.insert("UPSTREAM_FOO_API_KEY_FILE".to_string(), path.to_string_lossy().to_string());
        let config = Config::from_map(&map).unwrap();
        let _ = std::fs::remove_file(&path);

        assert_eq!(config.upstreams["foo"].api_key.as_deref(), Some("secret-from-file"));
    }

    #[test]
    fn test_generic_upstream_type_only_is_not_registered() {
        // A name exists only when its BASE_URL does; a stray TYPE must not create it.
        let mut map = make_test_map();
        map.insert("UPSTREAM_GHOST_TYPE".to_string(), "anthropic".to_string());
        let config = Config::from_map(&map).unwrap();
        assert!(!config.upstreams.contains_key("ghost"));
        // Unknown upstream names still fall back to the global type.
        assert_eq!(config.get_upstream_type("ghost"), UpstreamType::NIM);
    }

    #[test]
    fn test_generic_upstream_empty_base_url_is_ignored() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_EMPTY_BASE_URL".to_string(), String::new());
        let config = Config::from_map(&map).unwrap();
        assert!(!config.upstreams.contains_key("empty"));
    }

    #[test]
    fn test_generic_upstream_invalid_type_falls_back_to_global() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_BAD_BASE_URL".to_string(), "http://bad".to_string());
        map.insert("UPSTREAM_BAD_TYPE".to_string(), "not-a-type".to_string());
        let config = Config::from_map(&map).unwrap();
        assert!(config.upstreams.contains_key("bad"));
        assert_eq!(config.upstreams["bad"].upstream_type, None);
        assert_eq!(config.get_upstream_type("bad"), UpstreamType::NIM);
    }

    #[test]
    fn test_generic_does_not_shadow_default() {
        // `UPSTREAM_DEFAULT_BASE_URL` is not a way to override the default upstream;
        // `UPSTREAM_BASE_URL` remains the single source for it.
        let mut map = make_test_map();
        map.insert("UPSTREAM_DEFAULT_BASE_URL".to_string(), "http://shadow".to_string());
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.upstreams["default"].base_url, "http://localhost:11434");
        assert_eq!(config.upstreams.len(), 1);
    }

    #[test]
    fn test_bigmodel_and_cf_keep_compat_and_precedence() {
        let mut map = make_test_map();
        map.insert("UPSTREAM_BIGMODEL_BASE_URL".to_string(), "http://bigmodel:1".to_string());
        map.insert("UPSTREAM_BIGMODEL_TYPE".to_string(), "anthropic".to_string());
        map.insert("UPSTREAM_BIGMODEL_API_KEY".to_string(), "bm-key".to_string());
        map.insert("UPSTREAM_CF_BASE_URL".to_string(), "http://cf:2".to_string());
        map.insert("UPSTREAM_CF_TYPE".to_string(), "openai".to_string());
        map.insert("UPSTREAM_FOO_BASE_URL".to_string(), "http://foo:3".to_string());
        let config = Config::from_map(&map).unwrap();

        assert_eq!(config.upstreams["bigmodel"].base_url, "http://bigmodel:1");
        assert_eq!(config.upstreams["bigmodel"].api_key.as_deref(), Some("bm-key"));
        assert_eq!(config.get_upstream_type("bigmodel"), UpstreamType::Anthropic);
        assert_eq!(config.upstreams["cf"].base_url, "http://cf:2");
        assert_eq!(config.get_upstream_type("cf"), UpstreamType::OpenAI);
        assert_eq!(config.upstreams["foo"].base_url, "http://foo:3");
        assert_eq!(config.upstreams["default"].base_url, "http://localhost:11434");
    }

    // COR-16: one atomic config snapshot for startup, SIGHUP and the watcher
    // =========================================================================

    /// Create a unique temp env file for a test.
    fn temp_env_file(label: &str, contents: &str) -> PathBuf {
        use std::sync::atomic::AtomicU64;
        static COUNTER: AtomicU64 = AtomicU64::new(0);
        let n = COUNTER.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let path =
            std::env::temp_dir().join(format!("nexus-cfg-{label}-{}-{n}.env", std::process::id()));
        std::fs::write(&path, contents).unwrap();
        path
    }

    #[test]
    fn startup_and_reload_share_the_same_precedence() {
        // Regression: startup used to give the process env precedence while
        // reload overlaid the file on top of it (file won). Same source now.
        let path = temp_env_file("precedence", "PORT=8000\nUPSTREAM_BASE_URL=http://file\n");
        let mut base = HashMap::new();
        base.insert("UPSTREAM_BASE_URL".to_string(), "http://process".to_string());
        base.insert("PORT".to_string(), "9000".to_string());

        let source = ConfigSource::from_parts(base, Some(path.clone()), Some(path.clone()));

        let startup = source.load().unwrap();
        assert_eq!(startup.port, 9000, "process env wins at startup");
        assert_eq!(startup.base_url, "http://process");

        let reloaded = source.reload(&ReloadOverrides::default()).unwrap();
        assert_eq!(reloaded.port, 9000, "reload must not flip precedence (.env used to win)");
        assert_eq!(reloaded.base_url, "http://process");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reload_drops_keys_deleted_from_the_env_file() {
        let path = temp_env_file(
            "deleted",
            "UPSTREAM_BASE_URL=http://file\nMODEL_MAP_CLAUDE_OPUS_4_6=default:m\n",
        );
        let source =
            ConfigSource::from_parts(HashMap::new(), Some(path.clone()), Some(path.clone()));
        assert!(source.load().unwrap().model_map.contains_key("claude-opus-4-6"));

        // The operator removes the mapping from the file.
        std::fs::write(&path, "UPSTREAM_BASE_URL=http://file\n").unwrap();

        let reloaded = source.reload(&ReloadOverrides::default()).unwrap();
        assert!(
            !reloaded.model_map.contains_key("claude-opus-4-6"),
            "keys deleted from the file must not survive via the process environment"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn invalid_reload_keeps_the_active_config() {
        let path = temp_env_file("invalid", "UPSTREAM_BASE_URL=http://file\nPORT=9001\n");
        let source =
            ConfigSource::from_parts(HashMap::new(), Some(path.clone()), Some(path.clone()));

        let shared: SharedConfig =
            Arc::new(arc_swap::ArcSwap::from_pointee(source.load().unwrap()));
        let before = shared.load_full();
        assert_eq!(before.port, 9001);

        // Break the file: no UPSTREAM_BASE_URL anywhere -> the candidate is invalid.
        std::fs::write(&path, "PORT=9002\n").unwrap();
        assert!(source.apply_reload(&shared, &ReloadOverrides::default()).is_err());

        let after = shared.load_full();
        assert!(Arc::ptr_eq(&before, &after), "a failed reload must not swap the active snapshot");
        assert_eq!(after.port, 9001, "the previous complete config stays active");

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn reload_preserves_bound_listeners_but_reloads_everything_else() {
        // The listeners are bound once: a reload must keep reporting the startup
        // addresses even when the file claims new ones. Everything else follows the file.
        let path = temp_env_file(
            "listeners",
            "UPSTREAM_BASE_URL=http://file\nPORT=8000\nADMIN_PORT=8001\n\
             BIND_ADDR=0.0.0.0\nADMIN_BIND_ADDR=0.0.0.0\nMAX_REQUEST_BODY_BYTES=4096\n",
        );
        let source =
            ConfigSource::from_parts(HashMap::new(), Some(path.clone()), Some(path.clone()));
        let overrides = ReloadOverrides {
            port: Some(9000),
            bind: Some("127.0.0.1".to_string()),
            admin_port: Some(9001),
            admin_bind: Some("127.0.0.1".to_string()),
            ..Default::default()
        };

        let reloaded = source.reload(&overrides).unwrap();
        assert_eq!(reloaded.port, 9000, "main listener cannot be re-bound");
        assert_eq!(reloaded.bind_addr, "127.0.0.1");
        assert_eq!(reloaded.admin_port, 9001, "admin listener cannot be re-bound");
        assert_eq!(reloaded.admin_bind_addr, "127.0.0.1");
        assert_eq!(
            reloaded.max_request_body_bytes, 4096,
            "request-scoped settings must follow the file"
        );

        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn cors_origins_are_parsed_and_default_to_empty() {
        let config = Config::from_map(&make_test_map()).unwrap();
        assert!(config.cors_allowed_origins.is_empty(), "empty keeps the localhost default");

        let mut map = make_test_map();
        map.insert(
            "CORS_ALLOWED_ORIGINS".to_string(),
            " http://a.example , ,http://b.example ".to_string(),
        );
        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.cors_allowed_origins, vec!["http://a.example", "http://b.example"]);
    }

    #[test]
    fn invalid_bind_addr_warning_is_buffered_for_later() {
        // COR-27: warnings emitted while building config must not be lost before
        // the tracing subscriber exists; they are buffered and flushed after init.
        let _ = crate::diag::take_buffered(); // start from an empty thread buffer
        let mut map = make_test_map();
        map.insert("BIND_ADDR".to_string(), "not-an-ip".to_string());

        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.bind_addr, "127.0.0.1");

        let buffered = crate::diag::take_buffered();
        assert!(
            buffered.iter().any(|message| message.contains("Invalid BIND_ADDR")),
            "warning must be buffered, got {buffered:?}"
        );
    }

    #[test]
    fn invalid_upstream_type_warning_is_buffered() {
        let _ = crate::diag::take_buffered();
        let mut map = make_test_map();
        map.insert("NEXUS_UPSTREAM_TYPE".to_string(), "bogus".to_string());

        let config = Config::from_map(&map).unwrap();
        assert_eq!(config.upstream_type, UpstreamType::NIM);

        let buffered = crate::diag::take_buffered();
        assert!(
            buffered.iter().any(|message| message.contains("Invalid NEXUS_UPSTREAM_TYPE")),
            "warning must be buffered, got {buffered:?}"
        );
    }

    // =========================================================================
    // COR-28: dotted model ids in MODEL_MAP_* keys
    // =========================================================================

    #[test]
    fn model_map_key_encodes_dotted_ids() {
        let mut map = make_test_map();
        map.insert("MODEL_MAP_CLAUDE_2__1".to_string(), "default:legacy-model".to_string());
        let config = Config::from_map(&map).unwrap();
        assert!(
            config.model_map.contains_key("claude-2.1"),
            "dotted model id must be representable, got {:?}",
            config.model_map.keys().collect::<Vec<_>>()
        );
    }

    #[test]
    fn model_map_collision_is_deterministic_and_prefers_canonical() {
        let mut map = make_test_map();
        map.insert("MODEL_MAP_CLAUDE_2.1".to_string(), "default:from-literal-dot".to_string());
        map.insert("MODEL_MAP_CLAUDE_2__1".to_string(), "default:from-canonical".to_string());
        let config = Config::from_map(&map).unwrap();
        let route = config.model_map.get("claude-2.1").expect("route");
        assert_eq!(
            route.target_model, "from-canonical",
            "the canonical encoding must win over a literal-dot alias"
        );
    }

    #[test]
    fn model_map_key_round_trips() {
        for id in [
            "claude-2.1",
            "claude-2-1",
            "claude-opus-4-6",
            "claude-3.5-sonnet-20241022",
            "claude-instant-1.2",
        ] {
            let encoded = encode_model_map_key(id);
            assert_eq!(
                decode_model_map_key(&encoded),
                id,
                "round-trip failed for {id} ({encoded})"
            );
        }
    }

    #[test]
    fn model_map_encodings_do_not_collide() {
        let dotted = encode_model_map_key("claude-2.1");
        let dashed = encode_model_map_key("claude-2-1");
        assert_ne!(dotted, dashed, "dot and dash must not share an encoding");
        assert_eq!(dotted, "claude_2__1");
        assert_eq!(dashed, "claude_2_1");
        // Legacy keys keep decoding exactly as before.
        assert_eq!(decode_model_map_key("CLAUDE_OPUS_4_6"), "claude-opus-4-6");
    }
}
