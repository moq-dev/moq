# [M] Proven subscription tails have a bounded per-session memory cost

## Goal

In both Rust (`moq-net`) and JS (`@moq/net`), one session's lite-07 proven subscription tails together hold at most a fixed number of runs. When a session exceeds its cap, its costliest subscription ends with a retryable error (such as `UNROUTABLE`) and releases its runs, leaving other sessions unaffected. No tail ever folds a gap it was not told about.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit after closing [moq-dev/moq#13080](https://github.com/moq-dev/moq/pull/13080)): ✅ redesign around a simple per-session tail cap in Rust (matching JS) without a global `cache::Pool` ranking lock, without regressing `track_sparse_poll`, and without introducing the `#13268` data-loss bug (finished track cut mid-recovery reporting clean end with missing groups).

This came out of the review of [moq-dev/moq#9883](https://github.com/moq-dev/moq/pull/9883). The maintainer accepted the gap there and asked for it as a follow-up.

A proven `Tail` (`rs/moq-net/src/tail.rs`) is billed to the copy's pool (`Tail::follow`, `rebill`) at `RUN_OVERHEAD` per gap. `rebill` pays debt with `Ledger::fold_oldest`, which does nothing on a proven ledger, so a proven tail's bill stays live until its subscription ends. Each tail is bounded by `MAX_RUNS * RUN_OVERHEAD`, so one session opening many long-lived lite-07 subscriptions with reordering can still accumulate unbounded proven-tail memory unless capped per session.

Rust and JS: cap the total proven-tail runs that one session's subscriptions hold together, and end that session's costliest subscription with a retryable error when the session exceeds its cap. Don't forget runs to pay debt ([#9883](https://github.com/moq-dev/moq/pull/9883) removed that because it failed cleanly finished tracks), and keep the cap strictly per-session with no global `cache::Pool` ranking lock. Ensure cutting a subscription mid-recovery never turns a finished track with missing groups into a clean end.

Tests: in both Rust and JS, two proven tails on one session over the per-session cap end only the costliest subscription with a retryable error while a second session is unaffected; verify `track_sparse_poll` does not regress and cutting a finished track mid-recovery reports an error rather than a clean end.
