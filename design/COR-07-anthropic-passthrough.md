# COR-07 (front A): native Anthropic Messages passthrough

Status: prototype implemented on `wave3/c07-anthropic` (base `develop` = v0.29.1).
Scope: `/v1/messages` only. The provider trait, circuit breaker integration,
fallback models, token scaling and full metrics parity are follow-ups.

## 1. What the code does today

`proxy_handler` (`src/proxy/mod.rs`) always takes the OpenAI-adapter road:

1. Deserialize the body into `anthropic::AnthropicRequest`.
2. `transform::anthropic_to_openai` converts it into an `openai::OpenAIRequest`.
3. `get_context_limit` probes the upstream with an OpenAI chat-completions probe.
4. `streaming::handle_streaming` / `non_streaming::handle_non_streaming` send that
   OpenAI body and translate the OpenAI answer back to Anthropic shape.

For an `UpstreamType::Anthropic` upstream this is inconsistent with the rest of the
codebase:

- `Config::get_upstream_url` always appends `/v1/chat/completions`
  (`src/config.rs:794-801`), and `retry.rs` authenticates every upstream with
  `Authorization: Bearer` before adding `anthropic-beta`/`anthropic-version`
  (`src/proxy/retry.rs:311-333`).
- But `health.rs` already probes Anthropic upstreams the native way: `POST
  {base}/v1/messages`, `x-api-key`, `anthropic-version` (`src/health.rs:108-133`).
- The response translator only understands OpenAI chunks. Every native
  Anthropic SSE event (`message_start`, `content_block_start` with
  `server_tool_use`, `thinking_delta`, `signature_delta`, `message_delta`,
  `error`, …) fails `serde_json::from_str::<openai::StreamChunk>` and is counted
  as `nexus_sse_dropped_events_total{reason="invalid_json"}`
  (`src/proxy/streaming.rs:608-619`). The client would receive an empty turn.
- Non-streaming is equally lossy: `anthropic::ResponseContent` only models
  `text`, `tool_use` and `thinking` (`src/models/anthropic.rs:263-286`), so a
  native response carrying `server_tool_use`, `web_search_tool_result` or
  `redacted_thinking` cannot be represented.

So today an Anthropic upstream is addressed at the OpenAI URL with an
OpenAI-shaped body, and its native answer is discarded. COR-07 fixes that by
making the Anthropic dialect native end-to-end.

## 2. What "feels like Anthropic Messages" has to preserve

| Feature | Why it breaks on the OpenAI adapter |
|---|---|
| Model identity (`message.model`) | CC reads it from `message_start` / the JSON body; it must stay the client alias, never the routed upstream id. |
| Server tools (`server_tool_use`, `web_search_tool_result`, `web_fetch_tool_result`, `*_tool_result_error`, MCP/container blocks) | No OpenAI representation; they are unknown blocks that get dropped or fail to deserialize. |
| Extended thinking (`thinking_delta`, `signature_delta`, `redacted_thinking`) | Signatures are opaque and must never be rewritten; the adapter lowers them to `<previous_reasoning>` text. |
| Prompt caching (`cache_control` on system/text/tool_use/tool_result/image blocks) | The typed model only keeps it on text/system blocks; OpenAI messages have no equivalent. |
| `context_management`, `metadata`, `top_k`, `output_config`, `betas` | Native request fields; some are dropped or rewritten by the adapter. |
| Error envelope (`overloaded_error` 529, `rate_limit_error` 429, …) | Relaying the native body lets CC classify exactly as it does against api.anthropic.com. |
| Future block/event types | Anything the adapter does not know is a loss. A native relay does not need to know it. |

## 3. Alternatives

| # | Option | What it does | Pros | Risks / cons | Cost |
|---|---|---|---|---|---|
| A | **Pure byte relay** | Forward the raw request bytes (patch only `model`), relay the response bytes untouched. | Maximum fidelity; tiny code. | Response `model` stays the upstream id → breaks model identity, CC's context-window logic sees a foreign model. No `x-nexus-*` headers, no keep-alive, no retry, no metrics, no shutdown handling. | XS |
| B | **Decode/re-encode through the canonical IR** (`ir.rs`, `round_trip_anthropic`) | Anthropic → IR → Anthropic for requests, typed events for responses. | Typed, testable, already half-built (`ir.rs:550-555` names COR-07). | The IR is lossless only for what it models. `KnownContentBlock` drops unknown intra-block fields (`citations` on text, `cache_control` on tool_use/tool_result/image, …), and the response side only has three content variants. Extending it to every block type is a large, permanent maintenance burden for little gain over a relay. | L |
| C | **Hybrid semantic relay** (chosen) | Request: raw JSON value with only `model` replaced. Response: event-level relay, rewriting only `message_start.message.model`, parsing usage read-only. | Preserves every block/field/event by construction; model identity kept; small state machine; future-proof. | JSON re-encoding does not preserve key order/whitespace or duplicate keys (semantic fidelity, not byte fidelity). | M |
| D | **Conditional per path/beta** | Relay only when some beta/feature is present, adapter otherwise. | Could keep the old path for simple traffic. | Two dialects for one upstream depending on client input: unpredictable, doubles the test surface, and the adapter path is the lossy one. The upstream dialect, not the path, decides the wire format. | M-L |
| E | **Anthropic SSE → OpenAI chunk → existing Anthropic emitter** | Reuse the current stream machinery by decoding into OpenAI chunks first. | Reuses existing code. | Destroys exactly the native block types we want (server tools, thinking signatures, cache fields). | M |
| F | **Full provider trait** | Formal provider abstraction with per-dialect adapters. | The long-term architecture. | Explicitly another front (out of scope here). | XL |

## 4. Chosen design: C, hybrid semantic relay

Evidence for C over B: the typed layer that already exists is demonstrably
lossy for real Anthropic payloads (`ContentBlock::ToolUse` has no
`cache_control` field; `ResponseContent` has three variants), so a round-trip
through it would silently strip the features this task exists to preserve.
Evidence for C over A: the response model field is a hard identity contract
(`CLAUDE.md` "Model identity preservation BY DESIGN"), and NIG's operational
headers/keep-alive/shutdown behaviour must survive. C is the smallest design
that keeps both.

### 4.1 Request path

`proxy_handler` already parsed the body into `AnthropicRequest` for validation.
The prototype changes the extractor to `Bytes` so the **raw body** is still
available, then:

1. Resolve `(target_model, upstream_name)` as today.
2. If `config.get_upstream_type(upstream_name) == UpstreamType::Anthropic`:
   branch to `anthropic_passthrough::handle_anthropic_passthrough` **before**
   `edit_rescue` and before `anthropic_to_openai`.
3. `prepare_request_body` parses the raw bytes into `serde_json::Value` and
   replaces only `model` with `target_model`. Every other field survives:
   `system` (string or blocks), `tools` (including server tools),
   `thinking`, `cache_control`, `context_management`, `metadata`, `top_k`,
   `stop_sequences`, `output_config`, unknown future fields.

The shared body limit (`DefaultBodyLimit`) still applies because `Bytes`
buffers through the limited body. Validation (`validate_request`) still runs
before the branch.

Deliberately **not** applied on this path: the tiktoken context pre-check and
`max_tokens` clamping. They were calibrated against NIM's degenerate-200
behaviour and use a NIM-shaped probe; the native API owns its limits and returns
a native `invalid_request_error` (relayed verbatim). Re-enabling a native
pre-check is a phase-2 item.

### 4.2 Response path (streaming)

`create_anthropic_relay_stream` wraps the upstream byte stream with the
existing `SseParser` (`src/proxy/sse.rs`) and a pure state machine
`AnthropicRelay`:

- Every event is re-emitted in order with its event name:
  `event: <name>\ndata: <data>\n\n`.
- `message_start`: the JSON is re-encoded **only** to replace
  `message.model` with the original client alias. All other fields
  (`id`, `usage` with `cache_creation_input_tokens`,
  `cache_read_input_tokens`, `server_tool_use`, `service_tier`, …) are kept.
- All other events are relayed verbatim: `content_block_start/delta/stop`
  (text, tool_use, thinking, redacted_thinking, server_tool_use,
  web_search_tool_result, web_fetch_tool_result, mcp_tool_use, …), `ping`,
  `message_delta`, `message_stop`, `error`, and any unknown future event.
- Usage is parsed read-only (`message_start.message.usage`,
  `message_delta.usage`) for metrics; it is never rewritten.
- Idle keep-alive: a native `event: ping` every 30 s (the same interval as the
  NIM path's `anthropic.keep-alive`), with the existing per-model chunk
  timeout. On timeout/shutdown/transport error/buffer overflow the relay emits
  a native `error` event and closes the message if it was started.
- EOF without `message_stop`: the relay emits an `error` event and a
  `message_stop`, mirroring the NIM path's local close (COR-04) so CC never
  hangs on a truncated stream.

The per-model semaphore permit is held for the whole stream
(`hold_permit_for_stream`, now `pub(crate)`).

### 4.3 Response path (non-streaming)

The upstream body is relayed as bytes after `rewrite_non_streaming_body`
replaces only `model` (when the body is a JSON object with that field) and
extracts usage for metrics. Non-JSON or non-object bodies pass through
untouched. Status code and the allow-listed native headers are preserved.

### 4.4 Headers

Upstream request (`upstream_headers`):

- `x-api-key: <upstream key>` (native Anthropic auth; **no** `Authorization`)
- `anthropic-version`: client value or `2023-06-01`
- `anthropic-beta`: client betas merged with the proxy minimum
  (`prompt-caching-scope-2026-01-05`), deduplicated

Downstream response:

- `x-nexus-upstream-model` (the routed upstream model id)
- `x-ratelimit-remaining` / `x-ratelimit-queue-depth` (NIG backpressure)
- allow-list of native headers from the upstream (`request-id`,
  `x-request-id`, `retry-after`, everything `anthropic-ratelimit-*`)
- `x-should-retry` on relayed error responses, so CC's SDK keeps its retry
  semantics.

### 4.5 Errors and retry

`send_with_retry` reuses `classify_error` on the native error envelope
(`parse_upstream_error` already reads Anthropic's `error.type`/`error.message`).

- `Retryable` (429/5xx/529, overloaded, …): bounded exponential backoff with
  jitter, respecting the shutdown token.
- `Fixable`: **not** auto-fixed here. The NIM path halves `max_tokens`, which
  would break native invariants (`thinking.budget_tokens` must stay below
  `max_tokens`). The native error is relayed so CC decides.
- `Fatal`: relayed.
- A non-2xx final response is relayed with its status, body and allow-listed
  headers instead of being collapsed into a generic 502.

## 5. Verification

The prototype is tested at three levels (all deterministic; the repo has no
`proptest`, so table-driven enumeration is used):

1. **Pure functions** (`anthropic_passthrough_test.rs`):
   - request body: kitchen-sink request (cache_control on system/text/tool_use/
     tool_result/image, server tools, thinking, redacted_thinking,
     context_management, metadata, top_k, output_config, unknown block) →
     deep-equal after the model substitution; malformed body rejects.
   - response body: kitchen-sink native response (server tool blocks,
     citations, cache fields, service_tier, speed) → all fields equal except
     model; invalid JSON passes through unchanged.
   - headers: x-api-key present, no Authorization, version default/forwarded,
     beta merge.
   - relay state machine: every Anthropic event type × relayed verbatim;
     message_start model rewrite; usage aggregation; error flag; EOF
     finalizer; keep-alive event.
   - retry policy: Retryable retries, Fixable/Fatal relay, exhausted retries.
2. **Handler-level** (wiremock): non-streaming success (assert the upstream
   received the native body at `/v1/messages` with the native headers and the
   client got the original model back), native error relay (400), streaming
   relay of a full SSE transcript.
3. **Regression**: the existing NIM-path tests must stay green (`task check`).

## 6. Residual risks

- Behaviour change for existing `UpstreamType::Anthropic` configurations: they now get
  `POST {base}/v1/messages` with `x-api-key` instead of `POST {base}/v1/chat/completions`
  with `Authorization: Bearer`. That is the point of COR-07 (the old combination was
  incoherent), but an Anthropic-compatible endpoint that only speaks the OpenAI dialect
  must be configured as `openai` instead. An upstream that expects Bearer auth on a
  native Messages endpoint would also need the phase-2 auth-scheme option.
- The `Bytes` extractor is more lenient than the previous `Json` one: a body without
  `Content-Type: application/json` is now parsed instead of rejected with 415.
- Semantic, not byte, fidelity: JSON re-encoding changes key order and
  whitespace; duplicate object keys collapse. Anthropic's API is JSON-semantic,
  so this is acceptable, but it is not a byte relay.
- No pre-check / max_tokens clamp on this path: a too-large request relies on
  the native 400 (relayed). No context-overflow → `/compact` shortcut.
- No circuit breaker, fallback chain or token scaling in the prototype.
- Usage is not scaled to CC's window; on an Anthropic upstream the real numbers
  are the right ones, but a routed Anthropic-compatible upstream with a
  smaller window would not be rescaled.
- Tool ids are relayed verbatim (they are already native); the NIM-side
  sanitizer is not applied.
- `anthropic-beta` includes the proxy minimum beta even against a real
  Anthropic endpoint; this matches the existing behaviour of `retry.rs`.
- The health/discovery probe still speaks chat-completions for Anthropic
  upstreams (only `health.rs` is dialect-aware).

## 7. Phase-2 follow-ups

- Integrate the provider trait (front B) and move this relay behind an
  `AnthropicProvider` adapter.
- Native capability discovery (`/v1/models` or a native probe) + native
  context pre-check and `/compact` signalling.
- Circuit breaker, fallback models, token scaling and full metrics parity.
- Response header allow-list expansion after a differential test against
  api.anthropic.com.
- Optional byte-level model patch if a future consumer needs byte fidelity.
