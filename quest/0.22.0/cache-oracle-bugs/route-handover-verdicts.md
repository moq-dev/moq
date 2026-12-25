# [M] Preserve read completion and verdicts across route replacement

## Goal

Reads at a relay do not hang or lose backfill verdicts when the broadcast's route is replaced (such as after `GOAWAY`). All 4 cases from [#14199](https://github.com/moq-dev/moq/issues/14199) pass and are removed from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs`.

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny --changed=origin/main` passes) with no public API or wire changes; do not weaken route-failure error handling or drop-accounting invariants.

## Plan

### Verified code locations (`origin/main`)

- `rs/moq-net/src/model/origin/front.rs:1019-1033`: replacement copy handover waits for `asked.copy.poll_grouped(waiter)` or `asked.copy.poll_complete(waiter)` (unless `io.logical` is `Ended`, `io.copy` is complete, or metadata mismatches), which can leave history-only readers or post-handover `Oldest` ranges stranded on the old copy or stalled across handover.
- `rs/moq-net/src/model/resume/reader.rs:2127-2168` (`collect_drops`): drains drops only from `self.copies.last_mut()` (the serving copy) and misses verdicts already heard by backfill copies when a route hands over.

### Cases to fix (4 cases in `vectors/cache-oracle/cases/`)

1. `backfill_verdicts_after_handover`: verdicts a backfill had already heard are lost with the old route.
2. `history_reader_handover`: a reader of only history is not moved to the new route.
3. `group_taken_before_handover`: a reader that already took every group it wants still waits for the new route.
4. `oldest_range_after_handover`: a range from the oldest group, opened after the handover at a relay a live reader kept warm, never ends.

The earlier commits from closed [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) referenced in [#14199](https://github.com/moq-dev/moq/issues/14199) are against an older `main`; re-derive clean fixes against current `main`.

### Verification

- Delete all 4 entries from `KNOWN` in `rs/moq-net/tests/integration/cache_oracle/mod.rs` and confirm:
  - `just rs test -p moq-net --features async --test integration -E 'test(=cache_oracle::found_bugs_stay_fixed)'`
- Add focused unit tests in `rs/moq-net/src/model/resume/test.rs` and `rs/moq-net/src/model/origin/`.
- Run `verify-resume` and `verify-failover` (`rs/moq-net/verify/failover/FailoverChain.tla`), plus the `klaw` resume model from [PR #13987](https://github.com/moq-dev/moq/pull/13987) if merged first.
- Run `just check` and `just api-diff --deny --changed=origin/main`.

Public API: none. Wire: none.

## Required

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - lands the cache oracle harness and `vectors/cache-oracle/cases/` fixtures

## Closes

- [#14199](https://github.com/moq-dev/moq/issues/14199)

## Related

- [Bound an ordered reader's total gap wait across route switches](/quest/0.22.0/net-ordered-read-total-gap-budget.md) - edits `rs/moq-net/src/model/resume/reader.rs`
- [Replay moq-net cache-oracle cases against the @moq/net reader](/quest/0.22.0/js-net-oracle-case-replay.md) - replays the shared oracle cases in `@moq/net`
- [moq-dev/moq#13987](https://github.com/moq-dev/moq/pull/13987) - `klaw` resume model to run alongside `verify-resume` if merged first
