# [S] Bound a reporting reader's record without pool debt

## Goal

Bound a reporting reader's `Record` (`rs/moq-net/src/model/record.rs`) without pool debt by folding, past a run threshold, only runs that can never change (`delivered` and `Report::Final`), keeping stale skips (`skipped`, `written_off`, `Report::Withdrawable`, and `pending`) re-offerable until real pool debt.

Non-goals: changing `moq-lite` wire formats, public `moq-net` APIs, or the pool-debt fold path (`Fold::Debt`).

## Plan

Decided 2026-12-12 (maintainer, `/quest-run`, [moq-dev/moq#11431](https://github.com/moq-dev/moq/issues/11431)): ✅ fold only runs that can never change (`delivered` and `Report::Final`) past a run threshold without pool debt (rejected: the reporter's fold-everything-past-256 workaround in `donpark/moq@ac7d0972`, which runs `Fold::Debt` without debt and breaks `record.rs`'s documented stale-skip invariant that a wider budget still offers a stale skip again without debt).

Root cause verified on `main`: `Record::settle_with` (`rs/moq-net/src/model/record.rs`) runs `fold()` only when `owed` (`bill.debt() > 0`), while [moq-dev/moq#9579](https://github.com/moq-dev/moq/pull/9579)'s debt-free compaction only runs for non-reporting readers (`self.reported.is_empty() && self.pending.is_empty()`). Under `Pool::unbounded()` (the default) or a pool sized for video that rarely pressures a small audio track, a long-lived reporting reader retains every settled run in `Record::reported` and `delivered` indefinitely (reported at ~390 KB/min for an audio subscriber in a 4-member room).

Guidance:

- Add an immutable-only fold mode (alongside `Fold::Debt` and `Fold::Retire` in `Record::final_end`) that advances only across settled `delivered` runs and `Report::Final` runs, stopping before any `Report::Withdrawable`, `pending`, `skipped`, `written_off`, or `beside` miss that a wider budget could still re-offer. Check whether a `Report::Final` run can still overlap `skipped`/`written_off` for a wider-budget re-offer, and stop before any still-re-offerable stale skip so `raise` / `settle_stretch` never drops it without debt.
- Trigger this immutable fold in `Record::settle_with` when `self.runs()` crosses a run threshold, using amortized threshold growth (like `compact_at`) so records that cannot fold pay O(1) amortized work. Leave `pending` received runs and `rescan` untouched without debt.
- Distinct from [nested-front-sparse-record](/quest/0.22.0/nested-front-sparse-record.md), which fixes `Reader::next_drop` swallowing `unreported` drops on nested fronts over lite-05/06 sparse keys.
- Verify with unit tests in `rs/moq-net/src/model/record/test.rs`: (1) a long-lived reporting reader on an unbounded pool stays bounded in run count across alternating delivered and `Report::Final` runs; (2) stale skips (`skipped` / `written_off`) remain re-offerable when the budget widens without debt; (3) `pending` received runs are preserved without setting `rescan`. Run `cargo test -p moq-net` and `/verify-subscribe` if drop or stale-settlement invariants change.

Public API: none. Wire: none.

## Closes

- [#11431](https://github.com/moq-dev/moq/issues/11431)

## Related

- [Stop nested fronts from growing one record entry per group over lite-05/06 sparse keys](/quest/0.22.0/nested-front-sparse-record.md) - distinct nested-front drop-forwarding bug
- [Extend a reader's reported runs in place](/quest/m4/record-run-map.md) - orthogonal `Record::reported` coalescing optimization
