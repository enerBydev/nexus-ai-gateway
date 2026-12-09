# SEC-13 Audit Report: `enerBydev/nexus-beacon-receiver`

- **Date:** 2026-12-09
- **Auditor:** SEC-13 subagent (wave1-receiver)
- **Target:** https://github.com/enerBydev/nexus-beacon-receiver (public repo)
- **Snapshot:** `main` @ `68999c7` (`chore: remove unused dependencies`) — v0.4.0
- **Working copy:** `upstream/nexus-beacon-receiver/` inside `/tmp/opencode/wave1-receiver` (not tracked by the gateway repo), branch `sec-13-hardening`
- **Gateway side:** `/tmp/opencode/wave1-receiver` @ `wave1/receiver`, based on `develop` (v0.28.13)

## 1. Stack detected

| Layer | Technology |
|---|---|
| Language | Rust (edition 2021), single source file `src/lib.rs` (1117 lines) |
| Runtime | Cloudflare Workers (WASM, `wasm32-unknown-unknown`) |
| Framework | `worker` (workers-rs) 0.8.x, `#[event(fetch)]` + `Router` |
| Storage | Cloudflare D1 (SQLite), schema in `schema.sql` |
| Serialization | `serde` + `serde_json` |
| Deployment | Wrangler (`wrangler.toml`, `task deploy`), secrets via `wrangler secret put` |
| CI | GitHub Actions (`ci.yml`: cargo audit/test/clippy/fmt/wasm build) |

### Entry points

| Entry | Location | Notes |
|---|---|---|
| `POST /v1/beacon` | `src/lib.rs:446` `handle_beacon` | Auth required (`BEACON_AUTH_TOKEN`) |
| `GET /v1/stats` | `src/lib.rs:526` | Public, rate limited |
| `GET /v1/stats/summary` | `src/lib.rs:552` | Public, rate limited |
| `GET /v1/stats/shield` | `src/lib.rs:583` | Public, rate limited |
| `OPTIONS /*` | `src/lib.rs:613` | CORS preflight |
| Cron `0 * * * *` / `0 3 * * *` | `src/lib.rs:632` `cron` | Aggregation + retention cleanup |

Trust boundary: the only authenticated writer is the NEXUS gateway (`src/telemetry/beacon.rs` in the gateway repo sends `Authorization: Bearer <BEACON_AUTH_TOKEN>` and a JSON payload). `BEACON_AUTH_TOKEN` is a single shared secret; all instances use the same token.

## 2. Method

Manual review of `src/lib.rs`, `wrangler.toml`, `schema.sql`, `Taskfile.yaml`, `.github/workflows/*`, and `scripts/*`, focused on: auth/rate-limit ordering vs. body parsing, real body-size limits, JSON/type validation, `unsafe`, secret zeroization, constant-time token comparison, error leakage, vulnerable dependencies (`cargo audit`), and secret handling at deploy time. History was scanned for committed secrets. Fixes were implemented on branch `sec-13-hardening` in the clone and verified with the repo's own toolchain.

## 3. Findings

Severity: Critical / High / Medium / Low / Info. "Fixed" means a commit exists in `sec-13-hardening` (in the clone; **not pushed**).

| ID | Severity | Finding | Location (snapshot `68999c7`) | Status |
|---|---|---|---|---|
| SEC13-01 | Medium | Body-size limit not enforced on the actual read | `src/lib.rs:463-468, 477` | Fixed `a319bb1` |
| SEC13-02 | Medium | Panic (DoS) on multi-byte `Authorization` header | `src/lib.rs:396-404` | Fixed `f47b85d` |
| SEC13-03 | Medium | Internal `worker::Error` text leaked in 500 responses | `src/lib.rs:456, 464, 520, 545-546, 572, 598, 609, 615` | Fixed `5f05f20` |
| SEC13-04 | Low | Rate-limit window driven by request count, not time | `src/lib.rs:30-93` | Fixed `66dfb5c` |
| SEC13-05 | Medium | Vulnerable/yanked dependencies in `Cargo.lock` | `Cargo.lock` | Fixed `09c5b9b` (chrono remains) |
| SEC13-06 | Medium | Rate limiting is per-isolate only; no platform-level limit | `src/lib.rs:30-42`, `wrangler.toml` | Reported |
| SEC13-07 | Low | Token-length leak in constant-time comparison | `src/lib.rs:270-282` | Reported |
| SEC13-08 | Low | `unsafe` zeroization relies on invariants | `src/lib.rs:409-416` | Reported |
| SEC13-09 | Low | Crate-wide `#![allow(unused_must_use)]` | `src/lib.rs:20` | Reported |
| SEC13-10 | Low | Calendar-invalid and future dates accepted | `src/lib.rs:286-308` | Reported |
| SEC13-11 | Low | Replay / cross-instance overwrite possible with shared token | `src/lib.rs:504-520` | Reported |
| SEC13-12 | Low | Authenticated stat inflation; unbounded merged JSON maps | `src/lib.rs:131-166, 312-392` | Reported |
| SEC13-13 | Info | GitHub Actions pinned by tag, not commit SHA | `.github/workflows/ci.yml`, `auto-version.yml` | Reported |
| SEC13-14 | Info | Public stats endpoints unauthenticated by design | `src/lib.rs:526-610` | Accepted |
| SEC13-15 | Info | No committed secrets found; deploy is manual via Wrangler | whole repo + history | Verified |

### SEC13-01 — Body-size limit is advisory only (Medium) — FIXED

`src/lib.rs:463-468` only inspects the `Content-Length` header:

```rust
let content_length: usize =
    req.headers().get("Content-Length")?.unwrap_or_default().parse().unwrap_or(0);
if content_length > MAX_BEACON_BODY_BYTES { /* 413 */ }
```

A missing header, a non-numeric value (`.unwrap_or(0)`) or a chunked body all bypass the check, and `req.json()` (`src/lib.rs:477`) then reads the whole body. Impact: memory exhaustion / parsing DoS before the 10KB intent is enforced.

**Fix (`a319bb1`):** the body is read as a stream (`req.stream()`) through `read_body_capped`, which enforces `MAX_BEACON_BODY_BYTES` per chunk (`append_capped`), and is then parsed with `serde_json::from_slice`. The `Content-Length` check is kept as a fast-path reject. Unit tests cover within/exact/over limit, `usize` overflow, chunk concatenation, read errors and the stream limit.

### SEC13-02 — Panic on multi-byte Authorization header (Medium) — FIXED

`src/lib.rs:396-404` sliced a `String` at fixed byte index 7:

```rust
let prefix = &header[..7];
...
return &header[7..];
```

If a multi-byte UTF-8 character straddles byte 7 (e.g. `"Beareré token"`), Rust panics on the non-char-boundary slice. Header values are attacker-controlled, so this is a request-triggered panic (DoS, noisy 500s).

**Fix (`f47b85d`):** `extract_bearer_token` now uses `split_once(' ')` (always boundary-safe) and returns `Option<&str>`, requiring the `Bearer` scheme per RFC 7235 instead of falling back to the raw header. Tests include multi-byte inputs (`Beareré`, `Béarer`, `Bearer😀`) and wrong-scheme/tab cases.

### SEC13-03 — Internal error details leaked to clients (Medium) — FIXED

The `#[event(fetch)]` macro (workers-rs 0.8.3) converts a propagated `Err` into `Response::error(e.to_string(), 500)` (`worker-macros-0.8.3/src/event.rs:81`). Several handlers used `?` directly on D1 operations, e.g. `upsert_stmt.run().await?` (`src/lib.rs:520`), `stmt.all().await?` (`:545`), `result.results()?` (`:546`), `stmt.first(None).await?` (`:572`, `:598`), plus header and response-building calls. Any D1/SQL failure would return its message (SQL, binding details) to the caller.

**Fix (`5f05f20`):** all fetch handlers now map failures to a generic `500 {"error":"internal server error"}` via `internal_error()`/`finish()`; details go to `console_error!` only. The scheduled cron path keeps `?`/logging since it is not client-facing.

### SEC13-04 — Rate-limit window was traffic-driven, not time-driven (Low) — FIXED

`src/lib.rs:67-93`: `now_approx_secs()` was `REQUEST_COUNTER / 100`. Window expiry therefore depended on request volume: after a 100-request burst, the window would not reset until ~6000 more requests had been counted, blocking legitimate traffic for an arbitrary duration, while a sustained flood kept re-triggering resets.

**Fix (`66dfb5c`):** uses `worker::Date::now()` (JS `Date`; `SystemTime` is unavailable on wasm32-unknown-unknown) with a testable `check_rate_limit_at(now)` core. New test covers window expiry. The fixed-window CAS logic is unchanged.

### SEC13-05 — Vulnerable dependencies (Medium) — FIXED (partial)

`cargo audit` on the snapshot (81 dependencies):

| Crate | Version | Advisory | Resolution |
|---|---|---|---|
| serde_json | 1.0.150 | RUSTSEC-2026-0650 (stack overflow parsing untrusted input), RUSTSEC-2026-0649, RUSTSEC-2026-0659 | 1.0.157 |
| url | 2.5.8 | RUSTSEC-2026-0592 (stack overflow in `Url::origin()`) | 2.5.9 |
| tokio | 1.52.3 | RUSTSEC-2026-0386 (unsound, warning) | 1.54.1 |
| pin-project-lite | 0.2.17 | yanked | 0.2.19 |
| chrono | 0.4.44 | RUSTSEC-2026-0543 (unmaintained, warning) | **No fix available** — transitive from `worker` |

**Fix (`09c5b9b`):** targeted `cargo update` of the four crates above; `cargo audit` is now clean of vulnerabilities. `chrono` remains an accepted warning until `worker` drops it (upstream issue).

### SEC13-06 — Rate limiting is per-isolate only (Medium) — REPORTED

The counters are process-global `AtomicU32`s inside one Worker isolate. Cloudflare runs many isolates across colos, so the effective global limit is `isolates × 100` (beacon) / `× 200` (stats), and counters reset whenever an isolate is recycled. `wrangler.toml` configures no Cloudflare Rate Limiting rules or Rate Limiting binding.

**Recommendation:** add platform-level rate limiting (Cloudflare Rate Limiting Rules on the route, the Workers Rate Limiting binding, or a Durable Object token bucket). This is a deployment/config change that cannot be validated without deploying, so it was not implemented.

### SEC13-07 — Token length leaks through comparison timing (Low) — REPORTED

`constant_time_eq` (`src/lib.rs:270-282`) XORs byte-by-byte but loops `max(a.len(), b.len())` times, so timing reveals the length of the longer input (the expected token). Content is not leaked. **Recommendation:** compare fixed-size hashes/HMACs if token length must stay secret; a hash dependency (`sha2`) would need to compile to WASM, which the author deliberately avoided.

### SEC13-08 — `unsafe` zeroization (Low) — REPORTED

`zeroize_string` (`src/lib.rs:409-416`) uses `s.as_bytes_mut()` (unsafe: caller must keep UTF-8 valid) and writes zeroes with `write_volatile`, then `s.clear()` + compiler fence. As written it is sound (zero bytes are valid UTF-8 and the length is zeroed after), and it correctly zeroizes the `expected` secret copy and the header copy (which covers the borrowed token slice). Limitations: it only covers these copies, not the secret inside the JS/env plumbing, and future edits could break the UTF-8 invariant. **Recommendation:** use the `zeroize` crate (or `Zeroizing<String>`) if it compiles for the target.

### SEC13-09 — Crate-wide `#![allow(unused_must_use)]` (Low) — REPORTED

`src/lib.rs:20` suppresses ignored `Result`s for the whole crate to work around the scheduled-event glue. It also hides genuinely dropped errors elsewhere. **Recommendation:** scope the allow to the `cron` handler (or the generated glue) and re-check with `cargo clippy`.

### SEC13-10 — Date validation gaps (Low) — REPORTED

`is_valid_date` (`src/lib.rs:286-308`) checks `YYYY-MM-DD` shape and month 1-12 / day 1-31, but accepts impossible dates (`2026-02-31`) and any past/future date. Combined with SEC13-11 this allows replayed or backdated rows (old rows are eventually removed by the 90-day retention; future dates are never aggregated by the hourly cron, which only looks at today/yesterday). Data-integrity impact, not exploitable without the token.

### SEC13-11 — Replay and cross-instance overwrite (Low) — REPORTED

The beacon has no nonce or timestamp freshness check, and `INSERT OR REPLACE ... UNIQUE(instance_id, date)` (`src/lib.rs:504-520`, `schema.sql`) means any holder of the shared token can re-send (replay) or overwrite another instance's row for a date by choosing its `instance_id`. There is no per-instance authentication. Accepted for a privacy-preserving telemetry design, but worth documenting.

### SEC13-12 — Authenticated data inflation (Low) — REPORTED

A token holder can choose arbitrary hex `instance_id`s and valid-range dates, inflating `daily_global_stats`; additionally `merge_json_objects` (`src/lib.rs:131-166`) has no cap on the number of merged keys, so many distinct model/client keys from many instances can grow the aggregated JSON stored in D1. Values are capped at ingest (50 entries, 128-char keys, finite numbers), so this is storage inflation rather than injection. **Recommendation:** cap merged map entries during aggregation.

### SEC13-13 — CI supply chain (Info) — REPORTED

Workflows use tag-pinned actions (`actions/checkout@v5`, `taiki-e/install-action@v2`, `dtolnay/rust-toolchain@stable`, `softprops/action-gh-release@v3`), which can move. **Recommendation:** pin to commit SHAs (Dependabot can maintain them). Positive: no Cloudflare credentials are used in CI; deployment is manual (`task deploy`), and `GITHUB_TOKEN` scopes are minimal (`contents: write` only in release jobs).

### SEC13-14/15 — Accepted / verified (Info)

- Public `GET /v1/stats*` are unauthenticated by design; CORS is restricted to `CORS_ORIGINS` with a fail-closed production default and no wildcard fallback.
- No secrets in the working tree or history (the deleted `docs/IMPLEMENTATION-PLAN.md` only contained a `<the-secret-you-set-in-wrangler>` placeholder). `BEACON_AUTH_TOKEN` is set via `wrangler secret put`; `database_id` in `wrangler.toml` is an identifier, not a credential. `~/.nexus-ai-gateway.env` was not read, per instructions.

## 4. What was already done right (verified)

- **Ordering:** rate limit → Content-Type → Content-Length → **auth** → body read/parse. Auth precedes any body deserialization.
- **SQL injection:** all D1 statements use `worker::query!` with bound parameters; no user data is interpolated into SQL strings (including cron cleanup).
- **Input validation:** field lengths, hex-only instance id, date shape, semver-ish version charset, numeric ranges, finite floats (NaN/Infinity rejected), map entry caps and per-value caps.
- **Constant-time token comparison** for content (length aside, SEC13-07).
- **Generic client-facing error messages** in most paths (regression fixed in SEC13-03).
- **Secret hygiene:** no secrets in repo, token only via Wrangler secret, gateway `Debug` impl redacts the token.

## 5. Fixes implemented in the clone

Branch `sec-13-hardening` in `upstream/nexus-beacon-receiver/` (based on `main` @ `68999c7`). **Nothing was pushed or deployed.**

| Commit | Message | Diff |
|---|---|---|
| `a319bb1` | `fix(security): enforce a real body-size cap while reading beacon payloads` | 3 files, +129/−2 |
| `f47b85d` | `fix(security): make bearer extraction panic-free and require the Bearer scheme` | 1 file, +33/−16 |
| `5f05f20` | `fix(security): return generic 500 responses instead of leaking worker errors` | 1 file, +89/−26 |
| `66dfb5c` | `fix(rate-limit): use the wall clock instead of a request counter` | 1 file, +57/−41 |
| `09c5b9b` | `fix(deps): update serde_json, url, tokio and pin-project-lite to patched versions` | Cargo.lock, 10/10 |

Total vs `main`: 314 insertions, 91 deletions across 3 files (`src/lib.rs` +302/−81, `Cargo.lock` +11/−10, `Cargo.toml` +1).

## 6. Verification performed

| Check | Result |
|---|---|
| `cargo test` (baseline, before changes) | 43 passed, 0 failed |
| `cargo test` (after all changes) | **53 passed, 0 failed** (10 new tests) |
| `cargo clippy -- -D warnings` | Clean |
| `cargo fmt -- --check` | Clean |
| `cargo build --target wasm32-unknown-unknown --release` | **Success** (WASM target installed locally for this verification) |
| `cargo audit` (baseline) | 4 vulnerabilities + 3 warnings |
| `cargo audit` (after) | 0 vulnerabilities, 1 warning (chrono unmaintained) |

`cargo clippy --all-targets` still flags the pre-existing `assert!(true)` in the `it_compiles` test; CI runs clippy without `--all-targets`, and that test was left untouched.

## 7. Limitations / honest caveats

- **No live deployment or end-to-end test** against Cloudflare Workers/D1 was performed (explicitly out of scope). The WASM build compiles, but runtime behavior (streaming body reads, `Date::now()`) was not exercised in a real Worker. Native unit tests cover the pure logic; `read_body_capped` is tested with in-memory streams only.
- The `Content-Length` fast-path remains, but even a capped stream read cannot prevent Cloudflare from receiving the bytes; the fix bounds what is buffered/parsed in the Worker, not what the edge accepts (platform body limits still apply).
- Rate limiting remains per-isolate even after SEC13-04; the real global control (SEC13-06) needs a Cloudflare-side configuration or Durable Object that can only be validated by deploying.
- `cargo audit` reflects the advisory database as of 2026-12-09; `chrono` unmaintained remains an accepted transitive warning.
- The dependency fixes were done by updating `Cargo.lock` only (all constraints allowed it); no `Cargo.toml` version bumps were needed except adding `futures-util = "0.3"` (already in the tree via `worker`).
- Fixes are local commits in a cloned public repo; they have not been reviewed by the receiver's maintainers, pushed, or deployed.
