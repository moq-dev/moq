# [S] Align Rust forgotten-skip NotFound answer below a released Requests boundary

## Goal

Rust `moq-net` and JS `@moq/net` agree on returning `NotFound` for forgotten skipped keys below a released `Requests` boundary after idle expiry (removing Rust's post-append flip), pinned by mirrored parity tests once PR #12287 lands.

Non-goals: preserving per-key skip history in JS after release, adopting an arrivals ledger, or changing wire formats.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [#12408](https://github.com/moq-dev/moq/issues/12408)):
- ✅ Align Rust to JS's settled-boundary `NotFound` answer for forgotten skips below a released `Requests` boundary (after [moq-dev/moq#12287](https://github.com/moq-dev/moq/pull/12287)), keeping per-drop state bounded and removing Rust's post-append gap flip (rejected: preserving skipped keys in JS, Close).

Context: after [moq-dev/moq#12287](https://github.com/moq-dev/moq/pull/12287), releasing the last JS `Requests` handle advances the settled boundary (`#appended`) to the newest group so per-drop state stays bounded. On the script `create 0, create 2, release, expire, append 3`, JS reads key `1` as `NotFound` consistently, while Rust reads key `1` as skipped (`gap 0..1`) until `append 3`, then flips.

Steps:
- In Rust `moq-net` (`rs/moq-net/src/model/track/`), advance the settled boundary on releasing the last `Requests` handle (matching JS `#appended`) so forgotten skipped keys below that boundary answer `NotFound` both before and after a subsequent append, keeping per-drop state bounded and removing the post-append flip.
- Pin `create 0, create 2, release, expire, append 3` (reading key `1` both before and after `append 3`) in the shared/mirrored Rust and JS publisher-accounting parity tests (`js/net/src/publisher_accounting.test.ts` and Rust's matching parity test).
- Verify with `just test rs`, `just test js`, and `just check`.

Public API: none (behavior parity). Wire: none.

## Required

- [Bring @moq/net direct and relayed gap reporting into parity with Rust](/quest/0.22.0/js-publisher-accounting-parity.md) - lands the JS released-boundary `#appended` behavior ([moq-dev/moq#12287](https://github.com/moq-dev/moq/pull/12287))

## Closes

- [#12408](https://github.com/moq-dev/moq/issues/12408)
