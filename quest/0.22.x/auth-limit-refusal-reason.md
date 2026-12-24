# [S] Add limit refusal reason across moq-auth, moq-net, moq-relay, and stats

## Goal

Admission deciders (including `moq auth serve` on `Denial::TokenLimit` and `Denial::RemoteLimit`) can report a dedicated `limit` refusal reason instead of generic `refused`, so `moq-relay` closes capped MoQ sessions and refuses capped in-band token refreshes with `SessionError::TooManyRequests` (`0x7`), answers capped HTTP requests with `429 Too Many Requests`, and records capacity refusals separately under `sessions_refused.limit` / `moq_relay_sessions_refused_total{reason="limit"}` across Rust, `@moq/stats`, and docs without breaking mixed-version `outcomes.json` readers or the `0.22.x` additive `@moq/auth` JS API contract.

Non-goals: changing the auth-server-to-relay HTTP status contract (auth servers still return `401`/`403` with JSON `{"reason": "limit", ...}`; `moq-auth`'s client continues treating HTTP `429` from the auth server itself as an outage), widening the published `@moq/auth` `RefusalSchema.reason` union in place during `phase = "additive"` (deferred to [auth-limit-refusal-023.md](/quest/0.23/auth-limit-refusal-023.md)), adding new wire error codes (`0x7 TOO_MANY_REQUESTS` already exists in the draft, Rust, JS, and FFI), or adding embedder `Codes` hooks (removed in [moq-dev/moq#12576](https://github.com/moq-dev/moq/pull/12576)).

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` of [moq-dev/moq#13015](https://github.com/moq-dev/moq/issues/13015)):
- ✅ Add `Reason::Limit` (`"limit"`, keeping `Reason::Refused` last because of `#[serde(other)]`) in `moq-auth` and `RefusalKind::Limit` (`"limit"`) + `Refusals::limit` in `moq-net` (additive on `#[non_exhaustive]` types), and update `moq auth serve`'s `Denial::TokenLimit` and `Denial::RemoteLimit` to report `Reason::Limit` instead of `Reason::Refused` (rejected: leaving `TokenLimit`/`RemoteLimit` on `Reason::Refused`; overloading `Reason::Forbidden`).
- ✅ Map `Reason::Limit` to `SessionError::TooManyRequests` (`0x7`) for both initial session connect and in-band token refreshes (`attach`), so clients retry with backoff as caps free up (matching `drafts/draft-lcurley-moq-lite.md` line 1045) (rejected: mapping `Limit` only on initial connect while keeping `Unauthorized` on in-band refresh).
- ✅ Return HTTP `429 Too Many Requests` (instead of `401 Unauthorized`) from `From<&auth::Error> for http::StatusCode` for capped HTTP requests and any HTTP-level refusal response (rejected: keeping `401`).

Settled compatibility constraints for `0.22.x` (`phase = "additive"`):
- **Published `@moq/auth` API compatibility**: following the established maintainer precedent from [moq-dev/moq#10696](https://github.com/moq-dev/moq/pull/10696#issuecomment-7501417169) ([auth-embedded-transport.md](/quest/0.23/auth-embedded-transport.md)), keep `RefusalSchema.reason`'s closed 4-value union unchanged in `js/auth/src/contract.ts` during `phase = "additive"` because adding `"limit"` widens the exported `Refusal["reason"]` return type (breaking exhaustive callers and rejected by `sh/api-diff/breaks.awk:133`). Defer widening `RefusalSchema.reason` to [auth-limit-refusal-023.md](/quest/0.23/auth-limit-refusal-023.md) in `0.23`.
- **Mixed-version `outcomes.json` compatibility**: released `moq-stats` (`0.22.4`) `OutcomeConsumer::poll_next` (`rs/moq-stats/src/consume.rs:118`) fails on any unknown `Outcome::Refused.reason` string. Therefore, in `0.22.x`: (1) add unknown-reason fallbacks to both Rust and JS stats readers now so newly shipped readers tolerate future reasons, (2) count `limit` immediately in `sessions_refused.limit` (`totals.json`, `bucket.<epoch>.json`, `presence.json`, `Outcome::Summary.refused`) and `moq_relay_sessions_refused_total{reason="limit"}`, and (3) temporarily emit `reason: "refused"` on wire `Outcome::Refused` records in `rs/moq-stats/src/produce.rs` (`OutcomeTrack::write`) with a `TEMPORARY MIGRATION` marker for deletion in [auth-limit-refusal-023.md](/quest/0.23/auth-limit-refusal-023.md).

### Current state on `origin/main`

1. `rs/moq-auth/src/refusal.rs:10-43`: `#[non_exhaustive] pub enum Reason` has `Forbidden = 0`, `Expired = 1`, `Malformed = 3`, and `#[default] #[serde(other)] Refused = 2` (kept last for `#[serde(other)]`). `rs/moq-auth/src/serve.rs:361-376` maps both `Denial::TokenLimit` and `Denial::RemoteLimit` to `Reason::Refused`.
2. `rs/moq-net/src/stats/outcomes.rs:16-135`: `#[non_exhaustive] pub enum RefusalKind` and `#[non_exhaustive] pub struct Refusals` have `refused`, `unavailable`, `request`, `forbidden`, `membership`, and `expired`. `RefusalKind` currently has no `#[serde(other)]` fallback.
3. `rs/moq-stats/src/consume.rs:118` decodes each `outcomes.json` frame directly into `moq_net::stats::Outcome`, propagating decode errors to consumers, and `rs/moq-stats/src/produce.rs:1004` (`OutcomeTrack::write`) encodes each `Outcome` frame onto `outcomes.json`.
4. `rs/moq-relay/src/refusals.rs:24-37`: `From<&auth::Error> for RefusalKind` maps `Reason::Forbidden` and `Reason::Expired` and falls back to `RefusalKind::Refused` for everything else. `rs/moq-relay/src/internal.rs:786-795` iterates `RefusalKind::ALL` to expose `moq_relay_sessions_refused_total{reason}`.
5. `rs/moq-relay/src/auth.rs:245-289`: `From<&Error> for http::StatusCode` maps non-`Forbidden` `Error::Refused` to `401 UNAUTHORIZED`, and `session_error` maps non-`Expired`/`Malformed` `Error::Refused` to `SessionError::Unauthorized`. `rs/moq-relay/src/auth/refresh.rs:768-780` (`refuse`) already delegates in-band `attach` refusals to `SessionError::from(&err)`, so updating `session_error` covers both initial connect (QUIC, WebTransport, WebSocket, TCP/TLS/Unix) and in-band token refreshes.
6. `0x7 TOO_MANY_REQUESTS` already exists in `drafts/draft-lcurley-moq-lite.md:165,1045`, `rs/moq-net/src/error.rs:40,81,105`, `js/net/src/error.ts:51`, and `rs/moq-ffi/src/error.rs:66,137`.
7. `js/auth/src/contract.ts:424` (published `@moq/auth`) parses `RefusalSchema.reason` with `z.catch(z.enum(["refused", "forbidden", "expired", "malformed"]), "refused")`. `js/stats/src/frame.ts:57-64,217-232` (private `@moq/stats`) has `RefusalsSchema` (with `zeros(...)` default) and `OutcomeSchema` with a strict `z.enum(["refused", "unavailable", "request", "forbidden", "membership", "expired"])` and no unknown-reason fallback.

### Approach

- **`rs/moq-auth`**:
  - Add `Limit = 4` (with plain doc line) to `Reason` in `rs/moq-auth/src/refusal.rs`, keeping `#[default] #[serde(other)] Refused = 2` last so explicit discriminants and `#[serde(other)]` stay intact; update `Display` (`"limit"`) and `Reason::lease` (mapping `Self::Limit` to `crate::lease::Reason::Refused`, since limits apply at `connect`/`attach`).
  - Update `Denial::body` in `rs/moq-auth/src/serve.rs` so `Denial::TokenLimit { .. } | Denial::RemoteLimit { .. }` emit `Reason::Limit` (preserving their `root` attribution and HTTP `403` auth-server response status).
- **`rs/moq-net` and `rs/moq-stats` (preserving mixed-version readers)**:
  - Add `RefusalKind::Limit` (`"limit"`) and `Refusals::limit: u64` in `rs/moq-net/src/stats/outcomes.rs` (`ALL`, `as_str`, `count`, `add`, `regressed`, `RefusalCounters`). Add `#[serde(other)]` on `RefusalKind::Refused` so updated Rust `moq-stats` readers deserialize unknown future refusal reasons as `RefusalKind::Refused` instead of failing.
  - Because `Refusals` (`#[serde(default)]`, no `deny_unknown_fields`) and `RefusalsSchema` (`zeros(...)`) already ignore unknown keys and default missing keys to `0`, `sessions_refused.limit` on `totals.json`, `bucket.<epoch>.json`, `presence.json`, and `Outcome::Summary.refused` is immediately safe for older Rust and JS readers.
  - In `rs/moq-stats/src/produce.rs` (`OutcomeTrack::write`, `:1004`), add a `TEMPORARY MIGRATION` shim (marked for deletion in `0.23` by [auth-limit-refusal-023.md](/quest/0.23/auth-limit-refusal-023.md)) that maps `Outcome::Refused { reason: RefusalKind::Limit, .. }` to `RefusalKind::Refused` when encoding individual `outcomes.json` frames, while leaving in-process `Registry::outcomes()` events, `Outcome::Summary.refused.limit`, aggregate `sessions_refused.limit`, and Prometheus metrics reporting `Limit` / `"limit"` directly. This keeps already-released `moq-stats` 0.22.4 `OutcomeConsumer` clients decoding cleanly throughout `0.22.x`.
- **`rs/moq-relay`**:
  - Map `moq_auth::refusal::Reason::Limit` to `RefusalKind::Limit` in `rs/moq-relay/src/refusals.rs`.
  - Map `Error::Refused(refusal)` with `Reason::Limit` to:
    - `http::StatusCode::TOO_MANY_REQUESTS` (`429`) in `From<&Error> for http::StatusCode` (`rs/moq-relay/src/auth.rs`), so capped HTTP `/announced` and `/fetch` clients (and any HTTP-level refusal caller) receive `429`;
    - `moq_net::SessionError::TooManyRequests` (`0x7`) in `session_error` (`rs/moq-relay/src/auth.rs`), covering initial MoQ session admission (QUIC, WebTransport, WebSocket, TCP/TLS/Unix) and in-band token refreshes (`rs/moq-relay/src/auth/refresh.rs:768`).
  - Update the Prometheus metrics snapshot test in `rs/moq-relay/src/internal.rs` for `moq_relay_sessions_refused_total{reason="limit"} 0`.
- **JS schemas (`js/auth` and private `js/stats`)**:
  - In `js/auth/src/contract.ts:424`, keep `RefusalSchema.reason`'s union unchanged in `0.22.x` (`phase = "additive"`) so `just api-diff --deny` passes; add a doc comment noting `"limit"` is read as `"refused"` by `@moq/auth` until `0.23` (mirroring `TransportSchema` in [auth-embedded-transport.md](/quest/0.23/auth-embedded-transport.md)).
  - In private `js/stats/src/frame.ts`, add `limit: counter` to `RefusalsSchema` (`:57`) and update `OutcomeSchema` (`:222`) to `z.pipe(z.string(), z.catch(z.enum(["refused", "unavailable", "request", "forbidden", "membership", "expired", "limit"]), "refused"))` so `@moq/stats` accepts `"limit"` and falls back to `"refused"` on unknown future reasons.
- **Docs**:
  - Update `doc/bin/relay/auth.md` (contract `connect` refusal reasons list to include `"limit"`, noting `@moq/auth` parses `"limit"` as `"refused"` in `0.22.x` until `0.23`), `doc/lib/js/auth.md` (same `0.22.x` note), `doc/concept/stats.md` (`sessions_refused` reasons list to include `limit`, noting `0.22.x` `outcomes.json` emits `"refused"` on individual records for backwards compatibility while `sessions_refused.limit` and `Outcome::Summary.refused.limit` count `limit`), and `doc/bin/relay/http.md` (note `429 Too Many Requests` for capacity/limit refusals on public HTTP endpoints and `reason="limit"` on `moq_relay_sessions_refused_total`).

### Verification

- **Rust unit and integration tests**:
  - `rs/moq-auth`: round-trip `"limit"` in `refusal::tests`, verify unknown reasons still deserialize as `Reason::Refused`, and verify `Denial::TokenLimit` and `Denial::RemoteLimit` serialize `{"reason": "limit", ...}` in `rs/moq-auth/src/serve/test.rs`.
  - `rs/moq-net`: test `RefusalKind::Limit`, `Refusals::limit` (`count`, `add`, `regressed`), and unknown `RefusalKind` deserializing as `RefusalKind::Refused` in `rs/moq-net/src/stats/tests.rs`.
  - `rs/moq-stats`: verify `OutcomeTrack::write` encodes `Outcome::Refused { reason: RefusalKind::Limit, .. }` as `"refused"` on the `outcomes.json` wire (so a pre-`Limit` schema parses it) while `Outcome::Summary.refused.limit` and presence/totals tracks carry `limit`.
  - `rs/moq-relay`:
    - Extend `typed_refusal_preserves_transport_status` (`rs/moq-relay/src/auth.rs:1633`) to assert `Reason::Limit` -> `429 TOO_MANY_REQUESTS` and `SessionError::TooManyRequests`.
    - Extend `typed_refusals_keep_only_decider_attribution` (`rs/moq-relay/src/refusals.rs:106`) for `Reason::Limit` -> `RefusalKind::Limit`.
    - Add integration tests verifying: (a) initial MoQ session refusal with `Reason::Limit` closes with `SessionError::TooManyRequests` (`0x7`) and increments `sessions_refused.limit`, (b) in-band token refresh (`attach`) refused with `Reason::Limit` answers `AUTH_ERROR(0x7 TOO_MANY_REQUESTS)` so the client retries with backoff, and (c) capped HTTP `/announced` or `/fetch` returns `429 Too Many Requests`.
    - Verify Prometheus `/metrics` output includes `moq_relay_sessions_refused_total{reason="limit"}`.
- **JS tests**:
  - Verify `js/auth/src/contract.test.ts` parses `"limit"` as `"refused"` via `z.catch` in `0.22.x`.
  - Update `js/stats/src/stats.test.ts` for `RefusalsSchema.limit`, `OutcomeSchema` `"limit"`, and unknown-reason fallback.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: additive (`moq_auth::refusal::Reason::Limit`, `moq_net::stats::RefusalKind::Limit`, `moq_net::stats::Refusals::limit`; private `@moq/stats` `RefusalsSchema`/`OutcomeSchema`; published `@moq/auth` `RefusalSchema` unchanged until `0.23`). Wire: none (uses existing `0x7 TOO_MANY_REQUESTS` and keeps `outcomes.json` individual refusal records compatible with `0.22.x` readers).

## Closes

- [#13015](https://github.com/moq-dev/moq/issues/13015)

## Related

- [Add embedded to the @moq/auth Transport union](/quest/0.23/auth-embedded-transport.md) - same `0.22.x` additive / `0.23` breaking pattern for closed `@moq/auth` Zod enums
- [Widen @moq/auth RefusalSchema and emit limit on outcomes.json in 0.23](/quest/0.23/auth-limit-refusal-023.md) - `0.23` breaking follow-on widening `RefusalSchema.reason` and removing the `outcomes.json` compatibility shim
