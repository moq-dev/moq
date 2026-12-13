# [S] Preserve unreported skips when evicting a preceding delivered group

## Goal

Evicting a delivered group under pool debt preserves every unreported skip immediately after it so `poll_drop` and `SUBSCRIBE_SKIP` still deliver that skip once to every reader.

Non-goals: changing eviction order or cache capacity budgets.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10891](https://github.com/moq-dev/moq/issues/10891) (exposed by [moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871)).

Re-verified 2026-12-13: the issue's direct `evict_for_debt(0)` repro passes on `main` (and on `main` before #10871 merged); evicting the group alone re-skips nothing lost. The loss comes from paying debt through `pay_debt` → `shed_drops` → `forget_drops` (`rs/moq-net/src/model/track/state.rs`): with the track opened under a capacity, a shrink evicts group 0 and sheds the `1..10` skip run (no longer pinned once group 0 left on a local track; never pinned on a received copy) before the drop-reporting reader folded it into its `record.pending`. The reader's `DropCursor::next` (`cursor.rs`) then finds nothing, asks no fill, and hands out group `10` without ever reporting `(1, 10)`; under a tighter pool `(11, 20)` is shed at once too. Regression: `a_pool_shrink_keeps_the_unreported_skip_after_an_evicted_group` (ignored until the fix lands).

Steps:
- Fix per the PR's settled design so unreported skips stay visible to active drop-reporting readers regardless of debt shedding, and un-ignore the regression.
- Verify with `verify-subscribe` (or `kla` subscribe model checks) and check `js/net` for the same eviction/skip interaction.

Public API: none. Wire: none.

## Closes

- [#10891](https://github.com/moq-dev/moq/issues/10891)
