# NEXUS-AI-Gateway


API proxy translating Anthropic Messages API to OpenAI-compatible format.

![NEXUS-Instances](https://img.shields.io/endpoint?url=https%3A%2F%2Fnexus-beacon-receiver.enerby212.workers.dev%2Fv1%2Fstats%2Fshield)
[![CI](https://img.shields.io/github/actions/workflow/status/enerBydev/NEXUS-AI-Gateway/ci.yml?branch=main)](https://github.com/enerBydev/NEXUS-AI-Gateway/actions)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](https://opensource.org/licenses/MIT)
[![Rust](https://img.shields.io/badge/rust-1.96+-orange.svg)](https://www.rust-lang.org)

## Quick Start — For Humans

### Prerequisites

- Rust 1.96+ (`rustup update`)
- Claude Code binary installed (`claude --version`)
- Upstream API key (NVIDIA NIM, OpenRouter, etc.)

### Install and Build

```bash
git clone https://github.com/enerBydev/NEXUS-AI-Gateway.git
cd NEXUS-AI-Gateway
cargo build --release
```

### Configure

```bash
# Interactive setup wizard (fastest path to working)
# `cargo run` finds the binary wherever Cargo actually put it (CARGO_TARGET_DIR, etc.)
cargo run --release -- setup --quick
```

> **Note**: The wizard validates your API key, scans the Claude Code binary for model IDs, and writes `~/.nexus-ai-gateway.env` with sensible defaults.

### Start the Proxy

```bash
# Foreground mode
cargo run --release
```

For a long-running background service use the systemd user unit
(`task service-install`); there is no self-daemonizing mode.

### Point Claude Code at the Proxy

```bash
export ANTHROPIC_BASE_URL="http://localhost:8315"
export ANTHROPIC_API_KEY="proxy"  # Any non-empty value works
claude
```

### Verify It Works

```bash
# Health check
curl http://localhost:8315/health

# Or use the built-in test command
nexus-ai-gateway config test
```

---

## AI Assistant Context

> This section is designed for AI assistants to quickly understand and configure NEXUS-AI-Gateway.

### Project Card

| Key | Value |
|-----|-------|
| Category | API Gateway / Protocol Translator |
| Language | Rust (2021 edition) |
| Framework | Axum 0.7 + Tokio 1.x |
| Binary Name | `nexus-ai-gateway` |
| Config File | `~/.nexus-ai-gateway.env` |
| Default Port | 8315 |
| Health Check | `GET /health` returns `OK` |
| Metrics | `GET /metrics` returns Prometheus format |

### Request Flow

```mermaid
flowchart LR
    CC[Claude Code] -->|POST /v1/messages| GW[NEXUS-AI-Gateway]
    GW -->|Transform<br/>Anthropic->OpenAI| UP[Upstream Provider]
    UP -->|SSE Stream| GW
    GW -->|Transform<br/>OpenAI->Anthropic| CC
```

### Critical Environment Variables

| Variable | Purpose | Example |
|----------|---------|---------|
| `UPSTREAM_BASE_URL` | OpenAI-compatible endpoint | `https://integrate.api.nvidia.com` |
| `UPSTREAM_API_KEY` | Authentication key | `nvapi-...` |
| `MODEL_MAP_<claude_id>` | Route models to upstreams | `MODEL_MAP_claude_sonnet_4_6=default:meta/llama-3-70b` |

### Model Routing Syntax

Hyphens in Claude model IDs become underscores in env var names, and dots
become double underscores, so `claude-2.1` (`CLAUDE_2__1`) cannot be confused
with `claude-2-1` (`CLAUDE_2_1`). Keys written the old way (without `__`) keep
working unchanged.

```bash
MODEL_MAP_claude_opus_4_6=default:z-ai/glm5
MODEL_MAP_claude_sonnet_4_6=bigmodel:glm-4-plus
MODEL_MAP_claude_haiku_4_5=default:moonshotai/kimi-k2.5
MODEL_MAP_claude_2__1=default:legacy-model   # claude-2.1
```

Format: `MODEL_MAP_<claude_id_with_underscores>=<upstream_name>:<target_model>`

### Troubleshooting Quick Reference

| Symptom | Cause | Fix |
|---------|-------|-----|
| `Connection refused` | Proxy not running | Start with `nexus-ai-gateway` |
| `invalid_api_key` | Upstream key wrong | Check `UPSTREAM_API_KEY` |
| `model_not_found` | Model map invalid | Verify `MODEL_MAP_*` vars |
| `timeout` | Upstream slow | Increase `PERMIT_TIMEOUT_SECS` |
| `rate_limit` | Too many requests | Reduce `MAX_CONCURRENT_PER_MODEL` |

### LLMS.TXT

```
name: NEXUS-AI-Gateway
category: api-gateway
port: 8315
config: ~/.nexus-ai-gateway.env
setup: nexus-ai-gateway setup --quick
test: nexus-ai-gateway config test
logs: RUST_LOG=debug
```

---

## Architecture

```mermaid
flowchart TB
    subgraph Gateway["NEXUS-AI-Gateway"]
        direction TB
        Handler["/v1/messages Handler"]
        Transform["Protocol Transform"]
        Retry["3-Layer Retry System"]
        Concurrency["Per-Model Semaphore"]
        Stream["SSE Stream Bridge"]
    end

    CC["Claude Code"] -->|Anthropic API| Handler
    Handler --> Transform
    Transform --> Retry
    Retry --> Concurrency
    Concurrency -->|OpenAI API| Upstream["Upstream Provider"]
    Upstream -.->|SSE| Stream
    Stream -.->|Anthropic SSE| CC
```

**Key Design Decisions**:

- **Bidirectional translation**: Anthropic Messages API to OpenAI Chat Completions and back
- **3-layer retry**: Status code classification → Content-aware pattern matching → Structural error analysis
- **Auto-fix**: `max_tokens` overflow triggers halving (minimum 4096) with automatic retry
- **WebFetch interception**: Local execution of `web_fetch` tool calls with HTML-to-text conversion
- **Model identity preservation**: Responses return original Claude model IDs even when routed to different upstream models

---

## Configuration

### Environment Variables

#### Required

| Variable | Default | Description |
|----------|---------|-------------|
| `UPSTREAM_BASE_URL` | — | OpenAI-compatible API endpoint |
| `UPSTREAM_API_KEY` | — | Authentication key for upstream (or `OPENROUTER_API_KEY`). Also loadable from a file via `UPSTREAM_API_KEY_FILE` |

> **Secret from file (Issue #115):** any API-key variable accepts a `*_FILE` sibling
> (`UPSTREAM_API_KEY_FILE`, `OPENROUTER_API_KEY_FILE`, `UPSTREAM_BIGMODEL_API_KEY_FILE`,
> `UPSTREAM_CF_API_KEY_FILE`) pointing at a file whose trimmed contents are the secret —
> ideal for Docker/Kubernetes secrets and systemd `LoadCredential=`. The direct value
> wins when both are set; an empty/unreadable file is warned and ignored. See
> [SECURITY.md](SECURITY.md#secret-management--_file-convention-issue-115).

#### Server

| Variable | Default | Description |
|----------|---------|-------------|
| `PORT` | `8315` | HTTP server port |
| `BIND_ADDR` | `127.0.0.1` | Listener bind address (loopback-only by default). Set `0.0.0.0` to expose on all interfaces (opt-in). Also `--bind`. Legacy `HOST` is deprecated/ignored |
| `ADMIN_BIND_ADDR` | `127.0.0.1` | Bind address for the admin listener (`/metrics`, `/analytics`). Non-loopback requires `ADMIN_AUTH_TOKEN` |
| `ADMIN_PORT` | `8316` | Admin listener port; must differ from `PORT` |
| `ADMIN_AUTH_TOKEN` | — | Bearer token required by the admin listener when set |
| `CLIENT_AUTH_TOKEN` | — | Optional token for `/v1/messages` (`x-api-key` or Bearer); disabled when unset |
| `ALLOWED_IPS` | — | Optional comma-separated CIDR/IP allowlist (defense-in-depth). Empty = allow all; loopback always allowed |
| `CORS_ALLOWED_ORIGINS` | `http://localhost:8315` | Comma-separated allowed origins |

#### Model Routing

| Variable | Format | Description |
|----------|--------|-------------|
| `MODEL_MAP_<claude_id>` | `<upstream>:<model>` | Route Claude models to upstreams |
| `REASONING_MODEL` | `<model_id>` | Model for reasoning tasks |
| `COMPLETION_MODEL` | `<model_id>` | Model for completion tasks |

#### Proxy Behavior

| Variable | Default | Description |
|----------|---------|-------------|
| `MAX_CONCURRENT_PER_MODEL` | `5` | Concurrent requests per model |
| `PERMIT_TIMEOUT_SECS` | `180` | Max wait for semaphore permit |
| `MAX_QUEUE_DEPTH` | `20` | Max requests waiting per model before immediate 503 (Issue #59) |
| `WEB_FETCH_ENABLED` | `true` | Enable WebFetch interception |
| `WEB_FETCH_MAX_RETRIES` | `3` | Retries for WebFetch failures |
| `WEB_FETCH_TIMEOUT_SECS` | `15` | Timeout for WebFetch requests |
| `MAX_REQUEST_BODY_BYTES` | `33554432` | Maximum accepted request body (32 MiB). Raise for very large contexts; rejects with an Anthropic `413 request_too_large` JSON error |
| `NEXUS_DUMP_REQUESTS` | `false` | With `VERBOSE`, dump full request bodies (prompts included; metadata identifiers redacted). Keep off for shared logs |
| `EDIT_RESCUE_ENABLED` | `false` | Allow `edit_rescue` to rewrite workspace files. Under systemd, also add the workspace to `ReadWritePaths` |

#### State and logs

| Path | Purpose |
|---|---|
| `~/.local/state/nexus-ai-gateway/` | Scan snapshot and PID fallback (logs go to journald) |
| `~/.local/share/nexus-ai-gateway/` | Telemetry database and secret |
| `$XDG_RUNTIME_DIR/nexus-ai-gateway/` | PID file when the runtime directory exists |

`XDG_STATE_HOME`, `XDG_DATA_HOME` and `XDG_RUNTIME_DIR` override the defaults. Legacy files in `/tmp` are reported at startup and never deleted automatically.

#### Circuit Breaker

| Variable | Default | Description |
|----------|---------|-------------|
| `CB_ENABLED` | `false` | Enable circuit breaker |
| `CB_THRESHOLD` | `10` | Failures before opening circuit |
| `CB_RECOVERY_SECS` | `60` | Seconds before recovery attempt |

#### Model Discovery

| Variable | Default | Description |
|----------|---------|-------------|
| `DISABLE_PROBING` | `false` | Disable model capability probing |
| `MODEL_LIMIT_OVERRIDES` | — | JSON map of model→max_tokens overrides |
| `PROBE_CACHE_TTL_SECS` | `3600` | Probe result cache TTL |
| `PROBE_TIMEOUT_SECS` | `15` | Timeout for probe requests |

#### Context Window Sync

| Variable | Default | Description |
|----------|---------|-------------|
| `CC_CONTEXT_WINDOW` | `200000` | Manual override for CC's context window (tokens) |
| `CC_MODEL_CONTEXT_WINDOWS` | — | Per-model mapping: `model-id:tokens,model-id:tokens` |
| `CLAUDE_CODE_AUTO_COMPACT_WINDOW` | — | Auto-detected from Claude Code runtime (priority over `CC_CONTEXT_WINDOW`) |

Resolution priority (highest → lowest):
1. `CC_MODEL_CONTEXT_WINDOWS` per-model entry for the requested model
2. `CLAUDE_CODE_AUTO_COMPACT_WINDOW` (set automatically by Claude Code)
3. `CC_CONTEXT_WINDOW` (manual global override)
4. Capability registry entry for the routed upstream model (an *unverified* catalog value may only tighten the `200_000` default, never widen it)
5. `200_000` default

#### Advanced

| Variable | Default | Description |
|----------|---------|-------------|
| `DRAIN_TIMEOUT_SECS` | `30` | Graceful shutdown timeout |
| `RUST_LOG` | — | Log level (debug, info, warn, error) |
| `NEXUS_UPSTREAM_TYPE` | `nim` | Protocol variant (nim, anthropic, openai, openrouter) |
| `DEBUG` | `false` | Enable debug mode |
| `VERBOSE` | `false` | Enable verbose (trace) logging |
| `CC_OVERFLOW_THRESHOLD_PCT` | `80` | Context overflow threshold (range: 50-95) |

#### Additional Upstreams

Any upstream is registered generically from `UPSTREAM_<NAME>_BASE_URL`; `default` keeps using `UPSTREAM_BASE_URL`. `bigmodel` and `cf` are ordinary names (their existing keys keep working unchanged).

| Variable | Description |
|----------|-------------|
| `UPSTREAM_<NAME>_BASE_URL` | Endpoint for upstream `<name>` (registers it) |
| `UPSTREAM_<NAME>_API_KEY` | API key (wins over the file variant) |
| `UPSTREAM_<NAME>_API_KEY_FILE` | File containing the API key |
| `UPSTREAM_<NAME>_TYPE` | Per-upstream dialect (`anthropic`, `nim`, `openai`, `openrouter`); defaults to `NEXUS_UPSTREAM_TYPE` |

### Config File Search Order

1. `-c, --config <FILE>` (CLI flag)
2. `./.env` (current directory)
3. `~/.nexus-ai-gateway.env` (home directory)
4. `/etc/nexus-ai-gateway/.env` (system-wide)

---

## API Endpoints

| Endpoint | Method | Description |
|----------|--------|-------------|
| `/v1/messages` | POST | Main proxy endpoint (Anthropic Messages API) |
| `/v1/messages/count_tokens` | POST | Token count estimation |
| `/health` | GET | Health check |
| `/metrics` | GET | Prometheus metrics |

### Response Headers

| Header | Description |
|--------|-------------|
| `x-nexus-upstream-model` | The actual upstream model ID that served the request (Issue #75). Sent on every `/v1/messages` response, streaming and non-streaming. Claude Code still sees the original Claude model alias in the response body — model identity preservation is unchanged; this header is purely for operator visibility. |
| `x-nexus-context-limit` | Effective upstream context limit used for this request. |
| `x-nexus-context-source` | Where it came from: `override` (`MODEL_LIMIT_OVERRIDES`), `catalog` (capability registry), `probed` or `fallback`. |
| `x-nexus-context-verified` | `true` only when the capability data was confirmed against a live upstream; `false` for catalog/fallback guesses. |
| `x-nexus-cc-context-window` | Effective Claude Code context window after overhead resolution. |
| `x-nexus-max-output` | Cataloged maximum output tokens for the upstream model, when known. |
| `x-nexus-catalog-input-price-usd-per-mtok` / `x-nexus-catalog-output-price-usd-per-mtok` | Catalog price per million tokens, when known. This is catalog data, **not** an invoice. |
| `x-ratelimit-remaining` | Available concurrency permits for the request's model, captured at acquisition time. |
| `x-ratelimit-queue-depth` | Number of requests queued for the model's semaphore, captured at acquisition time. |

`/metrics` also exposes per-upstream-model series (Issue #76), labeled by `upstream_model` and `upstream_name`: `nexus_upstream_requests_total`, `nexus_upstream_duration_seconds`, `nexus_upstream_errors_total`, and `nexus_upstream_tokens_total`. Capability values are exported as `nexus_model_capabilities` (labels `model`, `upstream`, `kind`, `source`) and catalog prices as `nexus_model_catalog_price_usd_per_mtok` (labels `model`, `upstream`, `direction`).

---

## CLI Commands

| Command | Description |
|---------|-------------|
| `nexus-ai-gateway` | Start the proxy server |
| `nexus-ai-gateway setup` | Interactive configuration wizard |
| `nexus-ai-gateway setup --quick` | Fast mode (API key only) |
| `nexus-ai-gateway scan` | Scan Claude Code binary for model IDs |
| `nexus-ai-gateway scan --env` | Generate `.env` template |
| `nexus-ai-gateway scan --launcher` | Generate launcher script |
| `nexus-ai-gateway config show` | Display current configuration |
| `nexus-ai-gateway config set KEY VALUE` | Modify a setting |
| `nexus-ai-gateway config test` | Test connectivity and mappings |
| `nexus-ai-gateway status` | Check if the gateway runs (PID file or systemd unit) |
| `nexus-ai-gateway stop` | Stop it (PID file first, otherwise the systemd unit) |

### Global Options

| Flag | Description |
|------|-------------|
| `-c, --config <FILE>` | Use custom config file |
| `-p, --port <PORT>` | Override port |
| `-d, --debug` | Enable debug logging |
| `-v, --verbose` | Enable verbose logging |

---

## Development

```bash
# Build
cargo build --release

# Test
cargo test

# Lint
cargo clippy -- -D warnings

# Format check
cargo fmt --check

# Security audit
cargo audit
```

---

## Deployment

Deployment is **explicit**. Pulling (manually or through the `nexus-git-sync`
daemon) never rebuilds, installs or restarts anything: the `post-merge` hook
only prints a notice when the checkout is ahead of the installed binary.

### Deploy a new build

```bash
# Build + install the binary, then (re)install and restart the user service
task service-install

# Or the checked deploy: pull + build + install + restart + health check
./scripts/deploy.sh
```

### systemd Service

```bash
# Install/update the user service from the current build
task service-install

# Manage
systemctl --user start nexus-ai-gateway
systemctl --user status nexus-ai-gateway
journalctl --user -u nexus-ai-gateway -f
```

### Git sync daemon (pulls only)

`task git-sync-install` installs a user service that polls `origin/main` every
60 seconds and fast-forward pulls. It does **not** deploy:

```bash
task git-sync-install
task git-sync-status
task git-sync-log
```

<details>
<summary>Advanced: Manual systemd config</summary>

Create `~/.config/systemd/user/nexus-ai-gateway.service`:

```ini
[Unit]
Description=NEXUS-AI-Gateway
After=network.target

[Service]
Type=simple
ExecStart=%h/.cargo/bin/nexus-ai-gateway
Restart=on-failure
RestartSec=5

[Install]
WantedBy=default.target
```

Enable: `systemctl --user daemon-reload && systemctl --user enable --now nexus-ai-gateway`
</details>

---

### Verifying a release

Release assets include the binary, an SPDX SBOM and a Sigstore bundle. Build
provenance is attested by GitHub Actions.

```bash
# Signature (keyless, GitHub OIDC)
cosign verify-blob --bundle nexus-ai-gateway.bundle \
  --certificate-identity-regexp 'https://github.com/enerBydev/nexus-ai-gateway/' \
  --certificate-oidc-issuer https://token.actions.githubusercontent.com \
  nexus-ai-gateway

# Build provenance
gh attestation verify nexus-ai-gateway --repo enerBydev/nexus-ai-gateway
```

## License

[MIT](LICENSE) © enerBydev
