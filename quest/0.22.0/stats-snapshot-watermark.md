# [S] Guard moq-stats non-listed tracks and adopted identities with a timestamp watermark

## Goal

Extend `moq-stats`' aggregator replay guard (currently limited to listed bucket tracks in [moq-dev/moq#10577](https://github.com/moq-dev/moq/pull/10577)) with a per-node timestamp watermark across every shape (totals, presence, prefix) and keep that watermark across minted-identity adoption so older snapshots from lagging relays cannot double-count as resets or restarts.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10631](https://github.com/moq-dev/moq/issues/10631)): ✅ keep the per-node timestamp watermark across minted-identity adoption so re-reaching an older frame from the same node cannot look like a restart and fold into `retired` (rejected: resetting the watermark on adoption).

- Drop frames older than the newest observed timestamp per node on every shape (observe equal ones), relying on the total millisecond timestamp order from `rs/moq-stats/src/produce.rs`.
- Preserve the watermark when `settle_adopted` adopts a previous identity's shape.
- Add tests for re-resolve lagging snapshots on non-listed tracks and older frames arriving after minted-identity adoption.

## Closes

- [#10631](https://github.com/moq-dev/moq/issues/10631)
