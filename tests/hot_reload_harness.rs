//! COR-16 functional hot-reload harness.
//!
//! Black-box: spawns the real `nexus-ai-gateway` binary with throwaway
//! `HOME`/XDG directories and a temporary config file, points it at a local
//! upstream (wiremock, or a socket that closes immediately), and measures what
//! actually changes after `SIGHUP`.
//!
//! Nothing here touches the operator's real environment: the child is started
//! with `env_clear()`, no real credentials are used, ports are ephemeral, and
//! the process is terminated in `Drop` even when an assertion fails.
#![cfg(unix)]

use std::fs;
use std::io::Write as _;
use std::net::TcpListener;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use wiremock::matchers::{method, path};
use wiremock::{Mock, MockServer, ResponseTemplate};

const MODEL: &str = "claude-opus-4-6";

fn bin() -> &'static str {
    env!("CARGO_BIN_EXE_nexus-ai-gateway")
}

fn free_port() -> u16 {
    let listener = TcpListener::bind(("127.0.0.1", 0)).expect("ephemeral port");
    listener.local_addr().expect("local addr").port()
}

fn temp_root() -> PathBuf {
    // Keep scratch state inside the agent's approved temp area when it exists.
    let base = PathBuf::from("/tmp/opencode");
    if base.is_dir() {
        base
    } else {
        std::env::temp_dir()
    }
}

fn temp_dir(label: &str) -> PathBuf {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let n = COUNTER.fetch_add(1, Ordering::Relaxed);
    let dir = temp_root().join(format!("nig-reload-{label}-{}-{n}", std::process::id()));
    fs::create_dir_all(&dir).expect("temp dir");
    dir
}

fn openai_completion_body() -> serde_json::Value {
    serde_json::json!({
        "id": "test-123",
        "object": "chat.completion",
        "created": 0,
        "model": "mock-upstream-model",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": "Hello!" },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
    })
}

/// The complete config file for one generation. `ports` are what the file
/// *claims*; a reload deliberately cannot re-bind, so they may differ from the
/// ports the listener actually holds.
fn render(upstream: &str, extra: &str, ports: (u16, u16)) -> String {
    format!(
        "UPSTREAM_BASE_URL={upstream}\n\
         UPSTREAM_API_KEY=test-key\n\
         NEXUS_UPSTREAM_TYPE=nim\n\
         BIND_ADDR=127.0.0.1\n\
         ADMIN_BIND_ADDR=127.0.0.1\n\
         PORT={}\n\
         ADMIN_PORT={}\n\
         DISABLE_HEALTH_CHECK=true\n\
         TELEMETRY_ENABLED=false\n\
         WEB_FETCH_ENABLED=false\n\
         {extra}",
        ports.0, ports.1
    )
}

/// One running gateway under test.
struct Gateway {
    child: Child,
    root: PathBuf,
    config_path: PathBuf,
    log_path: PathBuf,
    upstream: String,
    port: u16,
    admin_port: u16,
}

impl Gateway {
    async fn start(upstream: &str, extra: &str) -> Self {
        let root = temp_dir("gw");
        for part in ["home", "state", "runtime", "data", "cache"] {
            fs::create_dir_all(root.join(part)).expect("xdg dir");
        }
        let port = free_port();
        let admin_port = loop {
            let candidate = free_port();
            if candidate != port {
                break candidate;
            }
        };
        let config_path = root.join("gateway.env");
        let log_path = root.join("gateway.log");
        fs::write(&config_path, render(upstream, extra, (port, admin_port))).expect("write config");

        let log = fs::File::create(&log_path).expect("log file");
        let child = Command::new(bin())
            .arg("--config")
            .arg(&config_path)
            .env_clear()
            .env("HOME", root.join("home"))
            .env("XDG_STATE_HOME", root.join("state"))
            .env("XDG_RUNTIME_DIR", root.join("runtime"))
            .env("XDG_DATA_HOME", root.join("data"))
            .env("XDG_CACHE_HOME", root.join("cache"))
            .env("PATH", "/usr/bin:/bin")
            .env("RUST_LOG", "nexus_ai_gateway=debug")
            .stdout(Stdio::from(log.try_clone().expect("clone log")))
            .stderr(Stdio::from(log))
            .spawn()
            .expect("spawn gateway");
        let gateway = Self {
            child,
            root,
            config_path,
            log_path,
            upstream: upstream.to_string(),
            port,
            admin_port,
        };
        gateway.wait_healthy().await;
        gateway
    }

    fn write_config(&self, text: &str) {
        let mut file = fs::File::create(&self.config_path).expect("write config");
        file.write_all(text.as_bytes()).expect("write config body");
    }

    fn log(&self) -> String {
        fs::read_to_string(&self.log_path).unwrap_or_default()
    }

    async fn wait_healthy(&self) {
        let client = reqwest::Client::new();
        let deadline = Instant::now() + Duration::from_secs(30);
        while Instant::now() < deadline {
            if let Ok(resp) = client
                .get(format!("http://127.0.0.1:{}/health", self.port))
                .timeout(Duration::from_secs(2))
                .send()
                .await
            {
                if resp.status().is_success() {
                    return;
                }
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!("gateway never became healthy\n--- log ---\n{}", self.log());
    }

    /// Rewrite the config file, send SIGHUP and wait until the reload is logged.
    async fn reload(&self, extra: &str, ports: Option<(u16, u16)>) {
        let ports = ports.unwrap_or((self.port, self.admin_port));
        self.write_config(&render(&self.upstream, extra, ports));
        let before = self.log().matches("Config SIGHUP reloaded").count();
        let status = Command::new("kill")
            .args(["-HUP", &self.child.id().to_string()])
            .status()
            .expect("send SIGHUP");
        assert!(status.success(), "kill -HUP failed");
        self.wait_for_log_count("Config SIGHUP reloaded", before + 1).await;
    }

    async fn wait_for_log_count(&self, needle: &str, count: usize) {
        let deadline = Instant::now() + Duration::from_secs(10);
        while Instant::now() < deadline {
            if self.log().matches(needle).count() >= count {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("timed out waiting for {count} x {needle:?}\n--- log ---\n{}", self.log());
    }

    async fn post_messages(
        &self,
        model: &str,
        token: Option<&str>,
        origin: Option<&str>,
        content_len: usize,
    ) -> (String, std::collections::HashMap<String, String>) {
        let body = serde_json::json!({
            "model": model,
            "messages": [{ "role": "user", "content": "x".repeat(content_len) }],
            "max_tokens": 64
        });
        let mut request = reqwest::Client::new()
            .post(format!("http://127.0.0.1:{}/v1/messages", self.port))
            .header("content-type", "application/json")
            .json(&body);
        if let Some(token) = token {
            request = request.header("x-api-key", token);
        }
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let response = request.send().await.expect("request reaches the gateway");
        let status = response.status().as_u16().to_string();
        let mut headers = std::collections::HashMap::new();
        for name in [
            "x-nexus-upstream-model",
            "x-nexus-cc-context-window",
            "x-ratelimit-remaining",
            "access-control-allow-origin",
        ] {
            let value = response
                .headers()
                .get(name)
                .and_then(|v| v.to_str().ok())
                .unwrap_or("<absent>")
                .to_string();
            headers.insert(name.to_string(), value);
        }
        headers.insert("_body".to_string(), response.text().await.unwrap_or_default());
        (status, headers)
    }

    async fn get_status(&self, port: u16, path: &str, token: Option<&str>) -> String {
        let mut request = reqwest::Client::new()
            .get(format!("http://127.0.0.1:{port}{path}"))
            .timeout(Duration::from_secs(3));
        if let Some(token) = token {
            request = request.header("x-api-key", token);
        }
        match request.send().await {
            Ok(response) => response.status().as_u16().to_string(),
            Err(_) => "refused".to_string(),
        }
    }

    fn stop(&mut self) {
        if self.child.try_wait().ok().flatten().is_some() {
            return;
        }
        let _ = Command::new("kill").args(["-TERM", &self.child.id().to_string()]).status();
        let deadline = Instant::now() + Duration::from_secs(5);
        while Instant::now() < deadline {
            if self.child.try_wait().ok().flatten().is_some() {
                return;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
        let _ = self.child.kill();
        let _ = self.child.wait();
    }

    /// Stop the process and remove the scratch directory (happy path only;
    /// on failure `Drop` keeps the logs for debugging).
    fn finish(mut self) {
        self.stop();
        let _ = fs::remove_dir_all(&self.root);
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        self.stop();
    }
}

struct Row {
    component: &'static str,
    before: String,
    after: String,
    expected_after: &'static str,
}

fn table(rows: &[Row]) -> String {
    let mut out = String::from(
        "\n| component | before reload | after reload | expected after |\n\
         |---|---|---|---|\n",
    );
    for row in rows {
        out.push_str(&format!(
            "| {} | {} | {} | {} |\n",
            row.component, row.before, row.after, row.expected_after
        ));
    }
    out
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_rebuilds_request_scoped_components() {
    let upstream = MockServer::start().await;
    Mock::given(method("POST"))
        .and(path("/v1/chat/completions"))
        .respond_with(ResponseTemplate::new(200).set_body_json(openai_completion_body()))
        .mount(&upstream)
        .await;

    // Generation 1: no auth tokens yet, small limits.
    let gen1 = "\
MODEL_MAP_CLAUDE_OPUS_4_6=default:stable-model\n\
MODEL_MAP_CLAUDE_SONNET_4_6=default:upstream-a\n\
CC_MODEL_CONTEXT_WINDOWS=claude-opus-4-6:100000\n\
CORS_ALLOWED_ORIGINS=http://one.example\n\
MAX_REQUEST_BODY_BYTES=1024\n\
MAX_CONCURRENT_PER_MODEL=2\n\
CB_ENABLED=false\n";
    let gateway = Gateway::start(&upstream.uri(), gen1).await;

    // Ports the operator *claims* in the file for the next generation.
    let claimed_main = free_port();
    let claimed_admin = loop {
        let candidate = free_port();
        if candidate != claimed_main {
            break candidate;
        }
    };

    // Generation 2: bigger limits + a different model map, still no auth.
    let gen2 = "\
MODEL_MAP_CLAUDE_OPUS_4_6=default:stable-model\n\
MODEL_MAP_CLAUDE_SONNET_4_6=default:upstream-b\n\
CC_MODEL_CONTEXT_WINDOWS=claude-opus-4-6:200000\n\
CORS_ALLOWED_ORIGINS=http://two.example\n\
MAX_REQUEST_BODY_BYTES=65536\n\
MAX_CONCURRENT_PER_MODEL=5\n\
CB_ENABLED=false\n";
    // Generations 3 and 4 rotate the auth tokens (enabling auth for the first
    // time in generation 3, which is itself a reload-only change).
    let gen3 = format!("{gen2}CLIENT_AUTH_TOKEN=client-one\nADMIN_AUTH_TOKEN=admin-one\n");
    let gen4 = format!("{gen2}CLIENT_AUTH_TOKEN=client-two\nADMIN_AUTH_TOKEN=admin-two\n");

    // ---- generation 1 -----------------------------------------------------
    let (full_status, full) =
        gateway.post_messages(MODEL, None, Some("http://one.example"), 16).await;
    assert_eq!(full_status, "200", "baseline request must succeed: {full:?}");
    let (route_status, route_before) =
        gateway.post_messages("claude-sonnet-4-6", None, None, 16).await;
    assert_eq!(route_status, "200", "model-map probe must succeed: {route_before:?}");
    let body_big_before = gateway.post_messages(MODEL, None, None, 1500).await.0;
    let main_old_before = gateway.get_status(gateway.port, "/health", None).await;
    let main_new_before = gateway.get_status(claimed_main, "/health", None).await;
    let admin_old_before_listener = gateway.get_status(gateway.admin_port, "/health", None).await;
    let admin_new_before_listener = gateway.get_status(claimed_admin, "/health", None).await;

    // ---- reload 1: limits, model map, CORS, claimed ports ------------------
    gateway.reload(&gen2, Some((claimed_main, claimed_admin))).await;

    // ---- generation 2 -----------------------------------------------------
    let (full_status, full_after) =
        gateway.post_messages(MODEL, None, Some("http://two.example"), 16).await;
    assert_eq!(full_status, "200", "post-reload request must succeed: {full_after:?}");
    let (route_status, route_after) =
        gateway.post_messages("claude-sonnet-4-6", None, None, 16).await;
    assert_eq!(route_status, "200", "model-map probe must succeed: {route_after:?}");
    let body_big_after = gateway.post_messages(MODEL, None, None, 1500).await.0;
    let main_old_after = gateway.get_status(gateway.port, "/health", None).await;
    let main_new_after = gateway.get_status(claimed_main, "/health", None).await;
    let admin_old_after_listener = gateway.get_status(gateway.admin_port, "/health", None).await;
    let admin_new_after_listener = gateway.get_status(claimed_admin, "/health", None).await;

    // ---- reload 2: enable auth for the first time -------------------------
    gateway.reload(&gen3, None).await;
    let client_old_gen3 = gateway.post_messages(MODEL, Some("client-one"), None, 16).await.0;
    let client_new_gen3 = gateway.post_messages(MODEL, Some("client-two"), None, 16).await.0;
    let admin_old_gen3 =
        gateway.get_status(gateway.admin_port, "/metrics", Some("admin-one")).await;
    let admin_new_gen3 =
        gateway.get_status(gateway.admin_port, "/metrics", Some("admin-two")).await;

    // ---- reload 3: rotate the tokens ---------------------------------------
    gateway.reload(&gen4, None).await;
    let client_old_gen4 = gateway.post_messages(MODEL, Some("client-one"), None, 16).await.0;
    let client_new_gen4 = gateway.post_messages(MODEL, Some("client-two"), None, 16).await.0;
    let admin_old_gen4 =
        gateway.get_status(gateway.admin_port, "/metrics", Some("admin-one")).await;
    let admin_new_gen4 =
        gateway.get_status(gateway.admin_port, "/metrics", Some("admin-two")).await;

    let rows = vec![
        Row {
            component: "model_map (x-nexus-upstream-model)",
            before: route_before["x-nexus-upstream-model"].clone(),
            after: route_after["x-nexus-upstream-model"].clone(),
            expected_after: "upstream-b",
        },
        Row {
            component: "context window (x-nexus-cc-context-window)",
            before: full["x-nexus-cc-context-window"].clone(),
            after: full_after["x-nexus-cc-context-window"].clone(),
            expected_after: "180000",
        },
        Row {
            component: "semaphore permits (x-ratelimit-remaining)",
            before: full["x-ratelimit-remaining"].clone(),
            after: full_after["x-ratelimit-remaining"].clone(),
            expected_after: "4",
        },
        Row {
            component: "CORS allow-origin",
            before: full["access-control-allow-origin"].clone(),
            after: full_after["access-control-allow-origin"].clone(),
            expected_after: "http://two.example",
        },
        Row {
            component: "body limit (1500B request)",
            before: body_big_before,
            after: body_big_after,
            expected_after: "200",
        },
        Row {
            component: "client token (old)",
            before: client_old_gen3,
            after: client_old_gen4,
            expected_after: "401",
        },
        Row {
            component: "client token (new)",
            before: client_new_gen3,
            after: client_new_gen4,
            expected_after: "200",
        },
        Row {
            component: "admin token (old)",
            before: admin_old_gen3,
            after: admin_old_gen4,
            expected_after: "401",
        },
        Row {
            component: "admin token (new)",
            before: admin_new_gen3,
            after: admin_new_gen4,
            expected_after: "200",
        },
        Row {
            component: "main listener (startup port)",
            before: main_old_before,
            after: main_old_after,
            expected_after: "200",
        },
        Row {
            component: "main listener (claimed new port)",
            before: main_new_before,
            after: main_new_after,
            expected_after: "refused",
        },
        Row {
            component: "admin listener (startup port)",
            before: admin_old_before_listener,
            after: admin_old_after_listener,
            expected_after: "200",
        },
        Row {
            component: "admin listener (claimed new port)",
            before: admin_new_before_listener,
            after: admin_new_after_listener,
            expected_after: "refused",
        },
    ];

    let rendered = table(&rows);
    println!("{rendered}");
    let mut failures = Vec::new();
    for row in &rows {
        if row.after != row.expected_after {
            failures.push(format!(
                "{}: observed {:?}, expected {:?} (before: {:?})",
                row.component, row.after, row.expected_after, row.before
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "hot-reload table (before | after | expected):{rendered}\nfailures:\n{}",
        failures.join("\n")
    );

    gateway.finish();
}

/// A TCP endpoint that accepts connections and closes them immediately: every
/// proxy attempt is a transport error, which is what charges the circuit breaker.
struct ClosingUpstream {
    port: u16,
    hits: Arc<AtomicUsize>,
    shutdown: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl ClosingUpstream {
    fn start() -> Self {
        let listener = TcpListener::bind(("127.0.0.1", 0)).expect("bind closing upstream");
        listener.set_nonblocking(true).expect("nonblocking");
        let port = listener.local_addr().expect("addr").port();
        let hits = Arc::new(AtomicUsize::new(0));
        let shutdown = Arc::new(AtomicBool::new(false));
        let thread_hits = hits.clone();
        let thread_shutdown = shutdown.clone();
        let handle = std::thread::spawn(move || {
            while !thread_shutdown.load(Ordering::Relaxed) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        thread_hits.fetch_add(1, Ordering::SeqCst);
                        drop(stream);
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                    Err(_) => break,
                }
            }
        });
        Self { port, hits, shutdown, handle: Some(handle) }
    }

    fn hits(&self) -> usize {
        self.hits.load(Ordering::SeqCst)
    }
}

impl Drop for ClosingUpstream {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn reload_applies_circuit_breaker_settings() {
    let upstream = ClosingUpstream::start();
    let base_extra = "\
MODEL_MAP_CLAUDE_OPUS_4_6=default:flaky-model\n\
MAX_CONCURRENT_PER_MODEL=5\n\
CB_ENABLED=false\n\
CB_THRESHOLD=1\n\
CB_RECOVERY_SECS=60\n";
    let gateway = Gateway::start(&format!("http://127.0.0.1:{}", upstream.port), base_extra).await;

    // Disabled breaker: every request reaches the upstream and is retried there.
    let hits0 = upstream.hits();
    let first_before = gateway.post_messages(MODEL, None, None, 16).await.0;
    let hits1 = upstream.hits();
    let second_before = gateway.post_messages(MODEL, None, None, 16).await.0;
    let hits2 = upstream.hits();
    assert_ne!(first_before, "200");
    assert_ne!(second_before, "200");
    assert!(hits1 > hits0, "disabled breaker must still contact the upstream");
    assert!(hits2 > hits1, "disabled breaker must not reject the second request");

    // Enable it through the watched config file + SIGHUP.
    let enabled_extra = base_extra.replace("CB_ENABLED=false", "CB_ENABLED=true");
    gateway.reload(&enabled_extra, None).await;

    // First request after reload trips the breaker (threshold = 1)...
    let hits3 = upstream.hits();
    let _ = gateway.post_messages(MODEL, None, None, 16).await.0;
    let hits4 = upstream.hits();
    assert!(hits4 > hits3, "the tripping request must reach the upstream");
    // ...so the next one is rejected without opening a single connection.
    let _ = gateway.post_messages(MODEL, None, None, 16).await.0;
    let hits5 = upstream.hits();
    assert_eq!(
        hits5, hits4,
        "an open circuit breaker must reject without contacting the upstream \
         (before: {hits2}-{hits1} hits per request after reload)"
    );

    gateway.finish();
}
