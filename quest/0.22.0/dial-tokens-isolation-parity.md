# [S] Isolate extra dial tokens and align Rust/JS Tokens::set with Dials

## Goal

`Dial::present` keeps every token presented for a dial isolated to that dial's session in both Rust (`moq-net`) and JS (`@moq/net`) instead of leaking extra tokens into the shared `Tokens` set (and draining or successor sessions), and Rust `Tokens::set` matches JS when `Dials` is configured by acting as a no-op.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ fix in `m3` (rejected: leaving extra dial tokens leaking and Rust/JS diverging).

Decided 2026-12-13 (maintainer, [moq-dev/moq#11626](https://github.com/moq-dev/moq/pull/11626#issuecomment-7684592679)): ✅ isolate extra dial tokens to that dial's session in **both** Rust and JS (JS has the exact same leak in `js/net/src/connection/dials.ts`), make Rust `Tokens::set` a patch-safe no-op when `Dials` is configured (matching JS `Reload`, avoiding a `0.22.0` breaking `Result` return), and drop the speculative Rust `Dial` cancellation signal (rejected: breaking `Result` error on `Tokens::set`; adding an unrequested cancellation signal to `0.22.0`).

Caused by [moq-dev/moq#9515](https://github.com/moq-dev/moq/pull/9515) (7 rounds, 5 API/behavioral choices finalized under `afk merge`, where a Sonnet second reviewer scored 9/10 in round 2 without reading the new diff).

1. **Isolate extra dial tokens to that dial's session in BOTH Rust and JS:**
   - **Rust (`rs/moq-net/src/reconnect.rs`, `rs/moq-net/src/client.rs`, `rs/moq-net/src/auth.rs`, `rs/moq-net/src/auth/tokens.rs`, `rs/moq-net/src/reconnect/dials.rs`):** Carry a signed dial's extra tokens on `Attempt` / `moq_net::Client` (alongside `setup_token` and `signed`) instead of calling `State::hold()` in `Tokens::commit()` before connect. Present them as session-scoped slots on that dial's `Link` when the session attaches (never in handle-wide `State::tokens`), before the session serves requests so early requests still wait on their answers. Update `Configured` (`verdict`, `status`, `answer`) to read signed extra-token verdicts/grants from the bound session's `Link` slots, and remove the "only the first is isolated" caveat from `rs/moq-net/src/reconnect/dials.rs`.
   - **JS (`js/net/src/connection/connect.ts`, `js/net/src/connection/tokens.ts`, `js/net/src/auth_session.ts`, `js/net/src/connection/dials.ts`):** When `establish(..., signed = true)` connects, present extra tokens directly on that session's `AuthSession` (session-scoped `Presented`, never in `HandleState.tokens`) instead of calling `hold()` -> `Handle.present()`. Update `Verdict` to read signed extra-token verdicts/grants from that session, and remove the identical leak caveat from `js/net/src/connection/dials.ts`.
   - Ensure the URL-`?jwt=` case (where all `Dial::present` tokens are extra tokens) is also session-scoped on both sides.
2. **Rust/JS `Tokens::set` vs `Dials` parity:**
   - JS `Connection` (`js/net/src/connection/pool.ts`) enforces mutual exclusion via its union type, and `@internal Reload` (`js/net/src/connection/reload.ts`) ignores `this.tokens` updates when `#dials` is set.
   - In Rust (`rs/moq-net/src/auth/tokens.rs`, `rs/moq-net/src/reconnect.rs`), mark `Tokens` as dial-driven when `Reconnect::with_dials` attaches so `Tokens::set` is a no-op (leaving `answered()` and `watch()` working on the latest dial's tokens, and never mutating `carry()` or `hold()`). Update doc comments on `Tokens::set` and `moq_tokio::Connection::tokens` (`rs/moq-tokio/src/connection.rs`).

Tests: Rust and JS unit/integration tests verifying:
- multi-token `Dial::present` during GOAWAY migration never offers the new dial's extra tokens to the draining predecessor;
- a successor dial never inherits a prior dial's extra or retiring tokens;
- a failed dial's extra tokens leave a draining predecessor untouched;
- `answered()` / `watch()` still observe signed extra tokens (including when URL carries `?jwt=`);
- calling `Tokens::set` in Rust when `Dials` is configured is a no-op, and JS enforces `Connection` mutual exclusion while `Reload`'s presentation guard ignores token updates when `Dials` is configured.

Public API: none (behavioral alignment). Wire: none.
