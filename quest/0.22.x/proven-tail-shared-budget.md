# [M] Proven subscription tails have a bounded total memory cost

## Goal

A relay's lite-07 subscription tails together never hold the shared cache pool over its target. When their proof can't fit, the subscription whose tail costs the most ends with a retryable error (such as `UNROUTABLE`) and releases its bill. In JS, which bills no pool, one session's tails together hold at most a fixed number of runs, with the same outcome past it. No tail ever folds a gap it was not told about.

## Plan

This came out of the review of [moq-dev/moq#9883](https://github.com/moq-dev/moq/pull/9883). The maintainer accepted the gap there and asked for it as a follow-up.

A proven `Tail` (`rs/moq-net/src/tail.rs`) is billed to the copy's pool (`Tail::follow`, `rebill`) at `RUN_OVERHEAD` per gap. `rebill` pays debt with `Ledger::fold_oldest`, which does nothing on a proven ledger, so a proven tail's bill stays live until its subscription ends. Each tail is bounded by `MAX_RUNS * RUN_OVERHEAD`. Many long-lived lite-07 subscriptions with reordering can still keep the pool over target, and writes on unrelated tracks then pay eviction debt for that inflated usage.

A proven copy's own arrivals (`TrackState::arrivals`, billed by `bill_arrivals`) are the same: since [moq-dev/moq#9958](https://github.com/moq-dev/moq/pull/9958), `shed_arrivals` folds nothing on a `lite-07` copy, so the budget covers those bills beside the session tails'.

Rust: when the pool still owes debt after its evictable groups, pick the proven tail with the largest bill and end its subscription with a retryable error. The resume or reroute path then re-proves it on a fresh subscription. Deciding which tail goes needs a ranking the pool can read without scanning every tail; its shape is the implementer's choice. Don't forget runs to pay debt: [#9883](https://github.com/moq-dev/moq/pull/9883) removed that because it failed cleanly finished tracks.

JS: cap the runs that one session's proven tails hold together, and end the costliest subscription past the cap (maintainer, 2026-12-22; rejected: a shared pool budget in JS).

Tests: in Rust, two proven tails over the pool target end only the costlier subscription with a retryable error, after which the pool is back within target. In JS, two proven tails over the session cap do the same, and a second session is unaffected.
