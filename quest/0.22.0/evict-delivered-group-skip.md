# [S] Preserve unreported skips when evicting a preceding delivered group

## Goal

Evicting a delivered group under pool debt preserves every unreported skip immediately after it so `poll_drop` and `SUBSCRIBE_SKIP` still deliver that skip once to every reader.

Non-goals: changing eviction order or cache capacity budgets.

## Plan

Imported 2026-12-06 from [moq-dev/moq#10891](https://github.com/moq-dev/moq/issues/10891) (exposed by [moq-dev/moq#10871](https://github.com/moq-dev/moq/pull/10871)).

Verified on `main`: `rs/moq-net/src/model/track.rs:2112-2130` (`evict_group`), `2642-2729` (`pins_drops`, `shed_drops`, `forget_drops`), and `4674-4694` (`pay_debt`). When a delivered group `key` is evicted (`evict_for_debt(0)`), removing `key` from `lookup` and re-skipping `1..10` interacts with `drops` / `DropCursor` / `shed_drops` so the reader never receives the `(1, 10)` skip before receiving group `10` and `(11, 20)`.

Steps:
- Add the exact regression test from `#10891` (`evicting_a_delivered_group_loses_the_skip_after_it`) to `rs/moq-net` and trace why `(1, 10)` disappears from `poll_drop`.
- Fix the root cause so unreported skips remain visible to active readers regardless of adjacent delivered-group eviction or debt shedding.
- Verify with `verify-subscribe` (or `kla` subscribe model checks) and check `js/net` for the same eviction/skip interaction.

Public API: none. Wire: none.

## Closes

- [#10891](https://github.com/moq-dev/moq/issues/10891)
