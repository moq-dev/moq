# [S] Retry first connect closed with TOO_MANY_REQUESTS

## Goal

A first connect closed with `TOO_MANY_REQUESTS` (`0x7`) retries under normal backoff in Rust (`rs/moq-net`) and JS (`js/net`), while every other first refusal still fails fast.

Non-goals: marking the reconnect policy established on `TOO_MANY_REQUESTS` (the retry timeout still bounds attempts until a real session establishes), changing post-established reconnect behavior, or retrying `Unauthorized`, `MalformedAuthToken`, `Expired`, or other refusals before establishment.

## Plan

Decided 2026-12-24 (maintainer): ✅ retry a first connect closed with `TOO_MANY_REQUESTS` under normal backoff in Rust and JS using typed retry classification alongside `Error::retry` (never matching on error variants in reconnect logic, per `AGENTS.md`), while keeping fail-fast for every other first refusal (rejected: keeping fail-fast on `TOO_MANY_REQUESTS` and leaving retries to apps; matching on `SessionError::TooManyRequests` directly in `reconnect.rs` or `reload.ts`).

Context: [moq-dev/moq#13501](https://github.com/moq-dev/moq/pull/13501) (`d104f74168^:quest/0.22.x/auth-limit-refusal-reason.md`) made relays close capped sessions (`Denial::TokenLimit` / `Denial::RemoteLimit`) with `SessionError::TooManyRequests` (`0x7`) expecting clients to back off until capacity frees up, while [moq-dev/moq#8817](https://github.com/moq-dev/moq/pull/8817) made all pre-established closes fail fast without reading error kinds.

1. **Typed retry classification (`rs/moq-net/src/error.rs`, `js/net/src/error.ts`)**:
   - Keep `Error::retry(&self) -> Retry` (`rs/moq-net/src/error.rs:507`) and `retry(err)` (`js/net/src/error.ts:527`) returning `Retry::Same` for session closes so request-level callers (`resume`, `moq-tokio`, `moq-relay`) keep their existing semantics.
   - Add a typed classification method alongside `Error::retry` in `rs/moq-net/src/error.rs` and a matching helper in `js/net/src/error.ts` that classifies `SessionError::TooManyRequests` / `SessionCode.TooManyRequests` as retryable before establishment, so neither `reconnect.rs` nor `reload.ts` matches on error variants.

2. **Rust reconnect (`rs/moq-net/src/reconnect.rs`, `rs/moq-net/src/reconnect/model.rs`)**:
   - In `Core::closed` (`rs/moq-net/src/reconnect.rs:1621-1636`), consult the typed classification on `err` before `self.fail_fast()` (`:1423`). Respect `self.config.once` and retry deadlines; when classified as retryable before establishment, fall through to normal backoff without setting `self.established = true` (similar in effect to `with_retry_from_startup` at `:691` for that error only).
   - Check `Core::walk_failed` (`rs/moq-net/src/reconnect.rs:1427-1435`) and dial failure callers (such as `moq-tokio`) for any handshake path that can reject with `TOO_MANY_REQUESTS` before `connected()` (for example, pre-`moq-lite-03` SETUP refusals) and thread the same typed classification through `Verdict` only if reachable; otherwise keep `walk_failed` unchanged and note why.
   - Update the `FirstWalkFailsFast` invariant in `rs/moq-net/src/reconnect/model.rs:743` so `Phase::Backoff` before `established` is permitted only for a `TOO_MANY_REQUESTS` close while still failing fast on every other first refusal.

3. **JS reconnect (`js/net/src/connection/reload.ts`, `js/net/src/connection/goaway.ts`)**:
   - At `js/net/src/connection/reload.ts:869` (`this.#establishedHref !== href` on a closed live session), consult the typed helper from `js/net/src/error.ts` so `SessionCode.TooManyRequests` retries via `#retry` without setting `#establishedHref = href`.
   - At `js/net/src/connection/reload.ts:959` (`afterDial` in `catch (err)`, defined in `js/net/src/connection/goaway.ts:150`), apply the same typed helper if a handshake rejects with `SessionCode.TooManyRequests`, while keeping fail-fast (`#giveUp(..., "page")`) for every other pre-established failure.

4. **Docs and verification**:
   - Update `doc/bin/relay/auth.md:23` (which currently states that a client whose first connect is refused stops) and any Rust/JS reconnect doc comments that claim every first refusal stops, noting that `TOO_MANY_REQUESTS` retries with backoff while other first refusals still fail fast.
   - Add unit and integration tests in `rs/moq-net` (`reconnect` and `reconnect/model`), `rs/moq-relay` or `rs/moq-tokio` (capped relay session with `Reason::Limit` / `--limits-remote 1`), and `js/net` (`reload.test.ts` / `retry.test.ts`) verifying: (a) a first connect closed with `TOO_MANY_REQUESTS` retries under backoff and connects once a slot opens, (b) `Config::once` and `Backoff::timeout` still stop it, and (c) `Unauthorized`, `MalformedAuthToken`, and `Expired` still fail fast on first connect.
   - Public API: none (internal classification helper). Wire: none.

## Closes

- [#13521](https://github.com/moq-dev/moq/issues/13521)
