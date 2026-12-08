# [M] Proven subscription tails share one memory budget

## Goal

A relay's lite-07 proven subscription tails and proven copies' arrival ledgers together never hold the shared Rust cache pool over its target. When their proof cannot fit after evictable groups are freed, the subscription or proven copy whose ledger costs the most ends with a retryable error (`StreamError::Unroutable`) and releases its bill. No proven tail ever folds a gap it was not told about.

Non-goals: JS pool byte budgeting (JS `cache.ts` has no byte pool; deferred until JS adds pool byte budgets).

## Plan

This came out of the review of [moq-dev/moq#9883](https://github.com/moq-dev/moq/pull/9883). The maintainer accepted the gap there and asked for it as a follow-up.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ add a pool-wide ranked registry of proven ledgers in Rust (`cache::Pool`) that ends the costliest proven subscription or copy with retryable `StreamError::Unroutable` when debt remains after evictable groups, move `TrackState::arrivals_bill` out of `cache::Extra` into that same proven-ledger accounting, and explicitly defer JS (no JS byte pool today) (rejected: per-session run cap in JS; calling `Ledger::give_up_oldest` under local debt without a pool ranker; Drop).

- A proven `Tail` (`rs/moq-net/src/tail.rs`) bills the copy's pool via `cache::Reader` (`Tail::follow`, `rebill`) at `RUN_OVERHEAD` per gap. `rebill` pays debt with `Ledger::fold_oldest`, which returns `None` on a proven ledger, so a proven tail's bill stays live until its subscription ends. Each tail is bounded only individually by `MAX_RUNS * RUN_OVERHEAD`.
- A proven copy's own arrivals (`TrackState::arrivals`, billed by `bill_arrivals` in `rs/moq-net/src/model/track.rs`) currently bill `cache::Extra` (invisible to `records_over()`), and since [moq-dev/moq#9958](https://github.com/moq-dev/moq/pull/9958) `shed_arrivals` folds nothing on a proven `lite-07` copy, so those bytes keep `pool.used` inflated and force unrelated tracks to pay eviction debt.
- Move `arrivals_bill` into the same proven-ledger accounting as `Tail` and give `cache::Pool` a ranked registry (similar to `cache::Edges`) so the pool can pick the proven ledger with the largest bill in O(log N) without scanning every tail, and signal its subscription or copy to end with `StreamError::Unroutable` (triggering the existing resume/reroute/give-back path to re-prove on a fresh subscription).
- Never forget runs to pay debt on a proven tail: [moq-dev/moq#9883](https://github.com/moq-dev/moq/pull/9883) removed that because it failed cleanly finished tracks.
- Tests (Rust): two proven tails (and proven copy arrivals) over the pool target end only the costlier subscription with retryable `StreamError::Unroutable`, after which the pool is back within target and the cheaper subscription stays alive.

Public API: none (internal cache/pool accounting). Wire: none.
