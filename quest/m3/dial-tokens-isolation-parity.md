# [S] Isolate extra dial tokens in Rust and JS and stop Rust Tokens::set from overwriting Dials

## Goal

`Dial::present` keeps every token presented for a dial (not just the first connection credential) isolated to that dial's session in both Rust (`moq-net`) and JS (`@moq/net`) instead of leaking extra tokens into the shared auth set (and draining or successor sessions). In Rust, `Tokens::set` is a no-op when the connection is driven by `Dials`, matching JS where `ConnectionProps.tokens` makes `Dials` mutually exclusive with live token updates.

Non-goals: breaking `Connection::tokens()` into `Option<Tokens>` or `Tokens::set` into `Result`, and adding a cancellation signal on Rust `Dial` (split out as a separate optional follow-up).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-0.22 design-gate audit): ✅ fix in `m3` (rejected: leaving extra dial tokens leaking and Rust/JS diverging).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ fix per-session extra-token isolation in both Rust and JS, make Rust `Tokens::set` a no-op under `Dials` now in `0.22.x` (patch-safe), and split optional Rust `Dial` cancellation out (rejected: changing `Connection::tokens()` to `Option<Tokens>` or `Tokens::set` to `Result` in `0.23.0`; Drop).

Caused by [moq-dev/moq#9515](https://github.com/moq-dev/moq/pull/9515).

1. **Isolate extra tokens in both Rust and JS:**
   - **Rust (`rs/moq-net/src/auth.rs`, `rs/moq-net/src/auth/tokens.rs`, `rs/moq-net/src/reconnect/dials.rs`):** Today `Tokens::commit` (`tokens.rs:197-210`) calls `state.replace(tokens)` and `state.hold()`, putting extra tokens into the handle's shared `state.tokens` set so a draining predecessor or a successor attaching before its own `commit` sees them. Scope all tokens from `Dial::present` to that dial's session/link (updating `Dial::present`'s doc comment in `dials.rs:153-159`).
   - **JS (`js/net/src/connection/tokens.ts`, `js/net/src/connection/connect.ts`, `js/net/src/connection/dials.ts`):** JS currently has the exact same leak (`hold()` in `tokens.ts:273-283` shares one `Held` per `AuthHandle` across sessions, and `dials.ts:44-48` documents the same caveat). Scope all tokens from `Dial.present` to that dial's session and update `dials.ts` docs.
2. **Rust `Tokens::set` no-op under `Dials` (`rs/moq-net/src/auth/tokens.rs`, `rs/moq-tokio/src/connection.rs`):**
   - JS public `Connection` (`js/net/src/connection/pool.ts:89`) has no `.tokens.set()` method because `ConnectionProps.tokens` is a `readonly string[] | Signal | Dials` union (and internal `Reload` ignores its private `Signal` when `Dials` is configured).
   - In Rust, `Connection::tokens()` (`rs/moq-tokio/src/connection.rs:1747-1753`) still hands out `Tokens` under `Credentials::Dials` (for `answered()` and `watch()`). Mark `Tokens` / `Configured` as dial-managed when attached via `Reconnect::with_dials` so `Tokens::set` is a no-op (and document this on `Tokens::set` and `Connection::tokens()`).

Tests: Rust and JS unit tests verifying multi-token `Dial::present` never leaks extra tokens to a draining predecessor or a subsequent dial, and a Rust test verifying `Tokens::set` is ignored when `Dials` drives the connection while `answered()` and `watch()` still work.

Public API: none (patch-safe behavioral fix). Wire: none.
