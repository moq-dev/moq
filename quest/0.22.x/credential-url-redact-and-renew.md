# [M] Consolidate URL redaction/JWT helpers and add @moq/auth renew()

## Goal

Consolidate `moq`'s five path-preserving internal URL redactors onto one shared helper (keeping `moq-tokio`'s host-only `Endpoint` dial redactor strictly separate so dial logs never print paths), export `redact_url` and `extract_jwt` across Rust (`moq-tokio`), `moq-ffi` (+ all retained bindings), and `@moq/net`, and add a sleep-aware half-lifetime `renew(sign, { signal })` async generator to `@moq/auth`, so downstream repos stop duplicating credential-stripping URL sanitizers and clock-drift-prone JWT renewal timers.

Non-goals: breaking existing `moq_tokio::RedactedUrl` or `?jwt=` + `tokens` behavior (refusing URL `?jwt=` combined with `tokens` is planned for `0.23` in [Refuse combining URL ?jwt= with configured tokens](/quest/0.23/refuse-url-jwt-with-tokens.md)), or adding a background timer loop inside `@moq/net` itself (`renew()` is an explicit caller-driven async generator using `@moq/clock`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan`):
- ✅ Plan both credential helpers in `0.22.x`: (1) consolidate internal URL redactors and export `redact_url` / `extract_jwt` across Rust, `moq-ffi` (+ all retained bindings), and `@moq/net`; (2) add a sleep-aware wall-vs-monotonic half-lifetime `renew(sign, { signal })` async generator to `@moq/auth` (rejected: URL helpers only; `renew()` only).

Verified state on `main` (`7ae570519b`):
- Five separate path-preserving URL redactors exist inside `rs/`:
  - `rs/moq-tokio/src/log.rs:337` (`pub struct RedactedUrl<'a>(&'a Url)`: strips userinfo, query, and fragment; keeps scheme, host, port, and path)
  - `rs/moq-auth/src/client.rs:569` (`fn redact(url: &Url) -> String`)
  - `rs/moq-hls/src/error.rs:260` (`pub(crate) fn redact(url: &url::Url) -> url::Url`)
  - `rs/moq-relay/src/cluster/key.rs:55` (`fn redact(peer: &str) -> String`)
  - `rs/moq-rtsp/src/error.rs:61` (`fn redact(text: &str) -> String`)
- Separate security-critical dial redactor (must NOT be replaced with path-preserving `redact_url`):
  - `rs/moq-tokio/src/connect.rs:294-324` (`pub(crate) struct Endpoint<'a>(pub &'a Url)`): deliberately drops BOTH path and query (keeping only `scheme://host[:port]`, except `unix://` where the path is the socket address) because LAN mesh membership proofs ride as path segments on raw QUIC and are replayable credentials.
- `rs/moq-net/src/auth.rs:64` & `rs/moq-net/src/auth/tokens.rs`: `jwt()` extraction exists as `pub(crate)` in `moq-net`, and `js/net/src/connection/tokens.ts:68` has internal `urlJwt(url)` matching `moq-net`'s first non-empty `?jwt=` rule, but neither is exported.
- `js/auth/src/index.ts`: exports `Claims`, `Key`, `KeySet`, `Scope`, `Path`, and `contract`, with no token-renewal schedule helper; `moq-dev/hang.live` (`app/src/relay.ts`) hand-rolls a sleep-aware wall-vs-monotonic half-lifetime JWT renewal loop to survive laptop sleep/wake.

Implementation guidance:
- **1. Shared URL redaction & JWT extraction across Rust, `moq-ffi`, and `@moq/net`**:
  - **Rust**:
    - Put the canonical redaction helper (`RedactedUrl` / `redact_url(&Url) -> String`) and `extract_jwt(&Url) -> Option<String>` (matching `moq_net::auth::jwt`'s exact first-non-empty `?jwt=` rule, or re-exporting from `moq-net` / `moq-tokio` so crates like `moq-auth`, `moq-hls`, `moq-relay`, `moq-rtsp`, and `moq-tokio` share one implementation without adding circular dependencies; `moq-auth` already depends on `moq-net`).
    - Replace only the five path-preserving `redact` implementations (`moq-tokio/src/log.rs`, `moq-auth/src/client.rs`, `moq-hls/src/error.rs`, `moq-relay/src/cluster/key.rs`, and `moq-rtsp/src/error.rs`, keeping `moq-rtsp`'s error-message-text wrapper calling the shared URL redactor where applicable).
    - Keep `Endpoint` (`rs/moq-tokio/src/connect.rs:294-324`) strictly out of path-preserving consolidation (or place a distinct host-only form beside `redact_url` if shared internally): dial logs in `tcp.rs`, `websocket.rs`, `backend.rs`, and `connection.rs` must NEVER print URL paths so LAN mesh membership proofs cannot leak into logs.
    - Strip userinfo, query parameters (including `?jwt=` and `?auth=`), and fragment consistently, and preserve valid scheme/host/IPv6-bracket/port/path formatting.
  - **`moq-ffi` and all retained bindings (`rs/moq-ffi/`, `py/`, `go/`, `swift/`, `kt/`, `cpp/`, `c/`)**:
    - Export top-level UniFFI functions `moq_redact_url(url: String) -> Result<String, MoqError>` (or an infallible best-effort string redactor so unparseable strings never leak secrets on error) and `moq_extract_jwt(url: String) -> Result<Option<String>, MoqError>` (returning `Ok(None)` when absent, `Err(MoqError::Url)` on malformed URL).
    - Expose idiomatic wrappers in Python (`moq`), Go (`go/wrapper`), Swift, Kotlin, C++ (`cpp/moq`), and C (`c/moq`), and run `just test interop --all`.
  - **JS (`js/net/src/index.ts`, `js/net/src/connection/tokens.ts`, `js/net/api/index.api.md`)**:
    - Export `redactUrl(url: URL | string): string` and `extractJwt(url: URL | string): string | undefined` (reusing `urlJwt` in `js/net/src/connection/tokens.ts`), matching Rust's exact rules (userinfo/query/fragment stripped; first non-empty `jwt` param returned).
    - Regenerate `js/net/api/index.api.md` via `just js fix`.
- **2. Sleep-aware `renew()` async generator in `@moq/auth` (`js/auth/src/renew.ts`, `js/auth/src/index.ts`, `js/auth/api/index.api.md`)**:
  - Export `async function* renew(sign: (signal: AbortSignal) => Promise<string>, options?: { signal?: AbortSignal; margin?: Duration; retry?: ... }): AsyncGenerator<string, void, void>` (check `@moq/clock` usage so tests drive it deterministically with `Manual` clock).
  - Decode the JWT's `exp` (and `iat` when present) using `@moq/auth`'s existing payload/claims parsing (without requiring the signing key on the client), compute the half-lifetime renewal target (bounded safely for very short or unbounded tokens, never spinning in a tight loop), and sleep in bounded wall-clock/monotonic steps or compare `Date.now()` against monotonic elapsed time so a laptop waking from sleep immediately renews an expired/near-expiry token instead of waiting out stale monotonic time.
  - Handle transient `sign()` failures with bounded jittered backoff while still respecting `signal` abort immediately, and never yield after `signal.aborted`.
  - Regenerate `js/auth/api/index.api.md` via `just js fix`.
- **Tests & verification**:
  - Unit tests across Rust (`moq-net`/`moq-tokio`/`moq-ffi`), retained bindings, `@moq/net`, and `@moq/auth` (including deterministic clock-jump / laptop-sleep tests for `renew()`, IPv6/userinfo/empty-`?jwt=`/multi-`?jwt=` edge cases for `redact_url` and `extract_jwt`).
  - Run `just api-diff --deny`, `just check`, and `just test interop --all`.
- **Downstream follow-ups**:
  - Once released, `moq-dev/obs`, `moq-dev/studio`, `moq-dev/hang.live`, and `kixel-ai/kixel.ai` can delete their local URL redactors, `?jwt=` parsers, and custom JWT renewal loops.

Public API: additive (`redact_url` / `extract_jwt` across Rust, `moq-ffi` + all retained bindings, and `@moq/net`; `renew()` in `@moq/auth`). Wire: none.

## Related

- [Refuse combining URL ?jwt= with configured tokens](/quest/0.23/refuse-url-jwt-with-tokens.md) - `0.23` follow-up making URL `?jwt=` + `tokens` a hard error
- [Gapless credential switch on live connections](/quest/0.24/connection-credential-switch.md) - `0.24` credential handover work
- [Add lossy frame reading to moq_net::track::Ordered and align @moq/net](/quest/0.22.x/track-latest-lossy-read.md) - companion helper for in-band renewal subscribers
