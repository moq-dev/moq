# [M] Proven subscription tails share one memory budget

## Goal

A relay's lite-07 subscription tails together never hold the shared cache pool over its target. When their proof can't fit, the subscription whose tail costs the most ends with a retryable error (such as `UNROUTABLE`) and releases its bill. No tail ever folds a gap it was not told about. Rust and JS match.

## Plan

This came out of the review of [moq-dev/moq#9883](https://github.com/moq-dev/moq/pull/9883). The maintainer accepted the gap there and asked for it as a follow-up.

A proven `Tail` (`rs/moq-net/src/tail.rs`) is billed to the copy's pool (`Tail::follow`, `rebill`) at `RUN_OVERHEAD` per gap. `rebill` pays debt with `Ledger::fold_oldest`, which does nothing on a proven ledger, so a proven tail's bill stays live until its subscription ends. Each tail is bounded by `MAX_RUNS * RUN_OVERHEAD`. Many long-lived lite-07 subscriptions with reordering can still keep the pool over target, and writes on unrelated tracks then pay eviction debt for that inflated usage.

A proven copy's own arrivals (`TrackState::arrivals`, billed by `bill_arrivals`) are the same: since [moq-dev/moq#9958](https://github.com/moq-dev/moq/pull/9958), `shed_arrivals` folds nothing on a `lite-07` copy, so the budget covers those bills beside the session tails'.

Recommended: when the pool still owes debt after its evictable groups, pick the proven tail with the largest bill and end its subscription with a retryable error. The resume or reroute path then re-proves it on a fresh subscription. Deciding which tail goes needs a ranking the pool can read without scanning every tail. Don't forget runs to pay debt: [#9883](https://github.com/moq-dev/moq/pull/9883) removed that because it failed cleanly finished tracks.

Open: whether the JS side, which bills no pool today, needs a budget at all, or only an aggregate run cap per session.

Tests: in Rust and JS, two proven tails over the pool target lead to only the costlier subscription ending with a retryable error, after which the pool is back within target.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to settle whether JS `@moq/net` uses a shared pool budget or an aggregate per-session run cap and how Rust ranks proven tails without scanning all tails, rewriting Goal and Tests to match if JS takes a per-session cap instead of the shared budget (verify: settled design is recorded in Plan and this wait is deleted).
