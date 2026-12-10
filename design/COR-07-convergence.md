# COR-07 convergence: provider trait + OpenAI adapters + native Anthropic passthrough

Worktree `wave3-c07-convergence`, branch `wave3/c07-convergence`.
Base `develop` = `2765380` (v0.29.1 + COR-16 hot reload).
Fronts merged, in order: `wave3/c07-provider`, `wave3/c07-adapters`, `wave3/c07-anthropic`.

This document records what was actually connected, which decisions were made
where the three fronts met, what still cannot be represented, and what risk
remains. It complements (does not replace) the three front designs:

- `design/COR-07-provider-trait.md` (trait, registry, multi-target router)
- `design/COR-07-openai-adapters.md` (Chat/Responses fidelity matrix)
- `design/COR-07-anthropic-passthrough.md` (native Messages relay)

## 1. Merge log

| # | Commit | Content |
|---|--------|---------|
| 1 | `f8cf918` | `Merge branch 'wave3/c07-provider'` |
| 2 | `c2f3b1a` | `Merge branch 'wave3/c07-adapters'` |
| 3 | `c608890` | `Merge branch 'wave3/c07-anthropic'` |
| 4 | `125a1c9` | `fix(cor-07): reconcile provider skeleton and passthrough tests with adapters and COR-16` |
| 5 | `b582843` | `feat(cor-07): drive the live proxy through the provider dialect and router headers` |
| 6 | `d992da2` | `test(cor-07): prove the converged wiring end to end against the real binary` |

### Conflicts

There were **no textual conflicts**: `git merge --no-ff` auto-merged all three
branches. `cargo check` then surfaced the real, semantic conflicts between
fronts that were developed against different snapshots:

| Conflict | Resolution |
|----------|------------|
| `openai::Delta.content` became `serde_json::Value` (string or typed parts) in the adapters front; the provider skeleton assumed `String` | Lower through `adapters::chat::ChatContent::from_value` in `OpenAiCompatProvider` (encode + stream decode), the same text-only reduction the live path uses. A non-text delta part no longer creates an empty text block. |
| `OpenAIRequest` gained `parallel_tool_calls` in the adapters front | The provider skeleton initialises it to `None`. |
| The passthrough handler test builds a `Config` literal; COR-16 added `cors_allowed_origins` | Added `cors_allowed_origins: Vec::new()` to the literal. |

The lesson is recorded deliberately: a clean merge only proves the text did not
overlap. The invariants of the other fronts are checked by the compiler and by
the suite, not by `git`.

## 2. What is wired now

### 2.1 Request path overview

```
POST /v1/messages  (raw Bytes, COR-16 body-limit middleware in front)
  └─ proxy_handler
       ├─ parse + validate_request (unchanged)
       ├─ resolve (target_model, upstream_name) from MODEL_MAP (unchanged)
       ├─ if upstream type == Anthropic:
       │     anthropic_passthrough::handle_anthropic_passthrough
       │       ├─ provider = build_provider(...)         <- provider front
       │       ├─ body = raw JSON with only `model` replaced
       │       ├─ provider.endpoint() / provider.auth()   <- /v1/messages, x-api-key
       │       ├─ provider.classify_error() for retries
       │       ├─ per-model permit, first-byte + chunk timeouts, shutdown
       │       ├─ attempt headers + COR-24 headers
       │       └─ SSE relay (SseParser) / non-streaming byte relay
       └─ else (NIM / OpenAI / OpenRouter):
             transform::anthropic_to_openai        <- COR-25 IR + adapters
             context pre-check (COR-24) ...
             streaming::handle_streaming / non_streaming::handle_non_streaming
               ├─ resilient_send(_raw)             <- retry/fallback/breaker
               ├─ attempt headers (router)
               └─ OpenAI SSE -> Anthropic SSE (adapters losses)
```

### 2.2 Anthropic dialect

- The native passthrough is the live behaviour for `UpstreamType::Anthropic`
  upstreams (global or per-upstream). It posts the client's original body to
  `{base}/v1/messages` with `x-api-key`, `anthropic-version` and the merged
  `anthropic-beta`; there is no `Authorization: Bearer` on this path.
- The **provider trait now owns the dialect** in the live path:
  `handle_anthropic_passthrough` builds an `AnthropicPassthroughProvider` and
  uses its `endpoint`, `auth` and `classify_error`. The duplicated
  `Config::get_upstream_messages_url` helper was removed; the header helper is
  now a projection of `provider.auth`.
- Streaming: every native event is relayed in order with its event name; only
  `message_start.message.model` is rewritten to the client alias. `ping`,
  `message_delta`, `error`, server-tool blocks, thinking/signature deltas and
  unknown future events pass through. Keep-alives are native `ping` events.
- Non-streaming: the body is relayed after rewriting only `model`; status and
  allow-listed native headers (`request-id`, `*anthropic-ratelimit-*`,
  `retry-after`) are preserved.
- Errors: the native envelope is relayed with its own status (400 stays 400,
  429/5xx are retried first), plus `x-should-retry`/`retry-after`.
- COR-24 capability headers (`x-nexus-context-*`, `x-nexus-max-output`,
  `x-nexus-catalog-*`) are emitted on native success responses. The native path
  skips the context pre-check by design, so the numbers are catalog/fallback
  resolution with honest provenance, not a probe.

### 2.3 OpenAI-compatible dialects

- The adapter front is wired into the live path: `ChatContent` (string or typed
  parts), `chat::stop_reason` (refusal/`length` precedence), `chat::tool_choice_to_chat`
  (+ `parallel_tool_calls`), `AdapterLoss` metrics, and the Responses adapter stays
  available.
- NIM behaviour is unchanged: the integration test asserts the mapped model,
  the Bearer key, the OpenAI message shape and that NIM still receives
  `chat_template_kwargs`. A plain `openai` upstream receives neither
  `chat_template_kwargs` nor `thinking`.
- The provider front's `OpenAiCompatProvider` is *not* the live encoder: the
  handler still uses `transform` + `streaming`. Its encode/decode is exercised
  by unit tests only and carries a documented allow.

### 2.3.1 Router wiring

Only the router's **output contract** is wired live:

- `x-nexus-target` (named upstream), `x-nexus-upstream-model`,
  `x-nexus-fallback-count` and `x-nexus-effort-effective` are emitted by both
  paths through `provider::router::AttemptHeaders`.
- `resilient_send` / `resilient_send_raw` now return the fallback count, so the
  header reports the real number of skipped upstream models instead of a
  hardcoded 0.
- Side effect (a fix): the streaming `x-nexus-upstream-model` header used to
  carry the pre-fallback model; it now carries the model that actually served.

The multi-target executor is **not** wired (see §3.2).

### 2.4 Effort (COR-09)

`EffortPolicy` is merged with `Inherit`/`Force`/`MaxSupported`.
`MaxSupported` remains the live policy (`max_supported_effort`), and the exact
supported-level registry is still the only thing allowed to authorise a level.
`Inherit` and `Force` are executor-only (nothing constructs them outside
tests), documented by a targeted allow. The effort actually sent is exposed as
`x-nexus-effort-effective`.

## 3. Decisions that did not get wired

### 3.1 OpenAI Responses: adapter ready, not wired

`UpstreamType::OpenAIResponses` was **not** added. The adapter
(`adapters::responses`: `request_from_ir`, `response_to_anthropic`,
`ResponsesStreamTranslator`) is complete and golden-tested, but the enum
variant alone would be a lie:

1. `Config::get_upstream_url` is hardcoded to `/v1/chat/completions`; Responses
   is `/v1/responses` and needs its own URL resolution everywhere.
2. `transform::dialect_capabilities` and `resolve_thinking_mechanism` match
   `UpstreamType` exhaustively; a variant must define tools/thinking/effort
   behaviour for the new dialect.
3. The streaming path parses Chat Completions chunks. Responses is a named-event
   SSE protocol with a different item model; `ResponsesStreamTranslator` exists
   but the handler's keep-alive, WebFetch, breaker and metrics loop is fused to
   the Chat event shape.
4. Non-streaming decodes `openai::OpenAIResponse`; Responses has a different
   response schema (`output`, `status`, `incomplete_details`).
5. Health probing (`health::build_probe_request`) and the provider registry
   would each need a Responses arm (and a provider implementation).

Wiring it safely means a new send/decode branch in `retry.rs`/`streaming.rs`,
which is exactly the handler rewrite the provider front defers. The documented
allow in `adapters/responses.rs` is the acceptance criterion for that future
change.

### 3.2 Multi-target routing: policy ready, executor not wired

`MODEL_TARGETS_*` is not read by `Config`; `MODEL_MAP` is still 1:1. The
router's ordering (`order_targets`), target parsing, failure decisions
(`decide_after_failure`, `decide_on_open_breaker`) and runtime health/latency
model are pure, tested policy with no executor. In particular:

- **Composite permit/breaker keys are deliberately NOT switched on.** With one
  target per alias there is no observable benefit, while changing the semaphore
  and circuit-breaker keys at once is invasive and touches the validated path.
  `TargetKey::permit_key` is ready for the executor front.
- Per-upstream rate limiting and a runtime health store do not exist.

### 3.3 Escape hatch for previously-Anthropic-typed OpenAI endpoints

The dialect is a property of the endpoint, not of the request. An upstream that
was configured `type=anthropic` but actually speaks OpenAI Chat Completions must
now be configured as `openai` (`UPSTREAM_<NAME>_TYPE=openai`, or the global
`NEXUS_UPSTREAM_TYPE`). There is intentionally **no runtime flag** to force the
old adapter path for an Anthropic-typed upstream: two wire formats behind one
type would be unpredictable. This configuration change is the documented escape
hatch.

## 4. Invariants preserved across the merges

| Invariant | Evidence |
|-----------|----------|
| COR-16 hot reload (auth, CORS, body limit, semaphores, breaker, model map) | `tests/hot_reload_harness.rs` (2 tests) green; the provider is rebuilt per request from the reloaded `Arc<Config>` snapshot; the integration test proves `MAX_REQUEST_BODY_BYTES` still returns 413 with zero upstream calls on the new passthrough path. |
| COR-25 canonical IR | `IrRequest`/`IrMessage`/`IrLoss` drive `transform` and the Chat/Responses adapters; the passthrough deliberately relays raw bytes because the typed Anthropic model is lossy for unknown intra-block fields (raw is the lossless choice; the IR is used where it is lossless). |
| COR-24 capabilities | Provider-scoped registry untouched; capability headers now also emitted on the native path (previously skipped by the early branch), with provenance. |
| COR-09 effort | `EffortPolicy` intact; exact supported-level registry still gates every level; `x-nexus-effort-effective` unchanged. |
| COR-08/21 SSE parser | The relay reuses `proxy::sse::SseParser`; the Chat golden-SSE fixture test and malformed/truncated stream tests are green. |
| Issue #75 model identity | Native relay rewrites `message_start`/body `model` to the client alias; Chat path still returns the alias while `x-nexus-upstream-model` exposes the real one. |

## 5. Behaviour changes

1. Anthropic-typed upstreams use `POST /v1/messages` + `x-api-key` (no Bearer).
2. Streaming `x-nexus-upstream-model` now reflects the post-fallback model.
3. New response headers `x-nexus-target` and `x-nexus-fallback-count`.
4. The handler accepts a body without `Content-Type: application/json` (it is
   parsed instead of rejected with 415) because the extractor is now `Bytes`.
5. Internal: `Config::get_upstream_messages_url` was removed; the provider owns
   the endpoint.

## 6. Losses and limits that remain

Native Anthropic path:

- No context pre-check, `max_tokens` clamp or `/compact` shortcut: the native
  upstream owns its limits and its error is relayed.
- No token scaling to CC's window (real Anthropic numbers are the right ones;
  a routed Anthropic-compatible upstream with a smaller window is not rescaled).
- No circuit breaker, model fallback chain, per-upstream rate limit or
  `edit_rescue`.
- No WebFetch interception: native server tools handle it upstream.
- No `x-nexus-effort-effective` (the client's thinking payload is forwarded
  untouched, so there is no resolved effort to report).
- Error responses carry no COR-24 headers (the OpenAI path behaves the same).
- Semantic, not byte, fidelity: JSON re-encoding changes key order/whitespace
  and collapses duplicate keys.

OpenAI path:

- Provider `encode`/`send`/`decode_stream` are not the live executor; the
  legacy `transform` + `retry` + `streaming` remain.
- Some adapter capabilities are prototypes (e.g. image parts inside
  `tool_result` need a per-model vision flag before they can be sent).

## 7. Verification

`task check` (fmt-check + clippy `-D warnings` + full test suite) is green.

773 tests total: 745 unit, 9 CLI/service, 7 new convergence integration tests,
2 hot-reload harness, 4 legacy integration, 3 toolchain sync, 3 version sync.

The convergence integration tests (`tests/cor07_convergence.rs`) run the real
binary against wiremock upstreams with `env_clear()` and throwaway HOME/XDG
directories (no real credentials):

1. NIM keeps the chat adapter (mapped model, Bearer, `chat_template_kwargs`).
2. OpenAI upstream gets no NIM-specific hints.
3. Named Anthropic upstream receives the original body at `/v1/messages` with
   `x-api-key` (never Bearer), and the native SSE is relayed event by event with
   server tools, signatures and model identity preserved.
4. Native non-streaming JSON is relayed with only `model` changed.
5. Native error envelope keeps its status and type.
6. Truncated native stream is closed locally (`error` + `message_stop`).
7. Body limit still returns 413 and never reaches the upstream.

At the unit level the fronts contribute their exhaustive tables: the Anthropic
block/event enumeration and relay state machine, the Chat/Responses vocabulary
matrix with mapped/dropped partitions and golden fixtures, provider contract
tests (auth, endpoints, capabilities, error classification), router ordering and
failure-decision tables, and EffortPolicy invariants.

## 8. Risks

- **Anthropic-typed upstreams change wire format.** Mitigated only by config
  (retype as `openai`). Deployments relying on the old incoherent combination
  must be audited before rollout.
- **No pre-check on the native path** means an oversized request burns a round
  trip and returns a native 400 instead of a local `/compact` hint.
- **Two executors coexist**: the provider skeleton and the legacy path. They can
  drift until the handler rewrite lands; the convergence tests pin the live
  behaviour, not the skeleton's.
- **Adapter matrix is data checked by tests**, not a proof of upstream behaviour:
  a field marked exact can still be rejected by a specific vendor.
- **Fallback-count header** depends on the retry loop's bookkeeping; the unit
  test pins the mapping, not every fallback branch of `retry.rs`.

## 9. Pending (in rough dependency order)

1. Handler rewrite to execute `ProviderRegistry` + router (permits, breakers,
   first-byte, clamp, overflow loop) with parity tests against `retry.rs`.
2. Extend `CanonicalEvent` for signatures, keep-alives, server tools and the
   empty-turn guard; move the Anthropic SSE emitter behind it.
3. `MODEL_TARGETS_*` config + hot reload, composite permit/breaker keys,
   per-upstream rate limiting, runtime health store.
4. `UpstreamType::OpenAIResponses` + `/v1/responses` URL + provider + stream
   decode branch, then delete the documented allow in `adapters/responses.rs`.
5. Native context pre-check / capability probe and token scaling policy for
   Anthropic upstreams.
6. Native error-path capability headers and metrics parity.
