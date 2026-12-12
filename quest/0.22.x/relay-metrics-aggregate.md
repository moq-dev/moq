# [M] Expose aggregate media traffic on relay /metrics without publishing a stats broadcast

## Goal

Operators scraping `moq-relay`'s internal `/metrics` endpoint can opt into a bounded aggregate-only collection mode in `moq_net::stats::Registry` that exposes node-wide media, session, and route traffic totals without publishing a `.stats` broadcast or allocating unbounded per-broadcast/per-viewer maps, with before/after benchmarks swept across stream and viewer counts.

## Plan

Decided 2026-12-12 (maintainer, `/quest-import`): ✅ add a bounded aggregate-only collection mode to `moq_net::stats::Registry` gated by an explicit `moq-relay` stats mode option and benchmarked across stream and viewer counts before converging or closing contributor draft PR [moq-dev/moq#11337](https://github.com/moq-dev/moq/pull/11337) (rejected: enabling automatically whenever `--internal-listen` is set; adopting `#11337`'s standalone `--stats-private-media` loopback path directly; requiring `--stats-enabled`).

- `rs/moq-net/src/stats.rs`: add an aggregate-only mode to `stats::Registry` that folds traffic, session, wire, control, and route counters directly into bounded aggregate storage without inserting per-broadcast `entries` or `(root, label)` maps (which otherwise leak when `moq_stats::Publisher` is not pruning via `Registry::report()`). Keep `broadcasts_started`/`broadcasts_ended` accurate using per-session viewer sets (which drop on session close), and avoid unbounded dynamically-named tier maps when unpruned (matching `rs/moq-relay/src/refusals.rs`).
- `rs/moq-relay/src/stats.rs`, `refusals.rs`, `cluster.rs`, `internal.rs`: add an additive stats mode config/CLI option selecting between off, aggregate-only `/metrics` collection, and full `.stats` publishing (keeping existing `--stats-enabled` behavior unchanged for `phase = "additive"`), unify `refusals.rs`'s private aggregate registry with the new mode, and reuse `internal.rs`'s existing `/metrics` encoding.
- Add a rerunnable benchmark swept over both stream count and viewer fan-out count comparing stats disabled, aggregate-only, and full publishing, and verify bounded memory across high broadcast/session churn with no `Publisher`.
- Coordinate with contributor draft PRs [moq-dev/moq#11337](https://github.com/moq-dev/moq/pull/11337) (converge or supersede with benchmark evidence) and leave retrieval counters ([moq-dev/moq#11338](https://github.com/moq-dev/moq/pull/11338)) separate.

Public API: additive (aggregate collection mode on `moq_net::stats::Registry` and `moq-relay` stats config). Wire: none.

## Closes

- [#11394](https://github.com/moq-dev/moq/issues/11394)
