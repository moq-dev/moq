# [M] Reopen upstream OLD groups after delivery folds when max age widens

## Goal

When a reader widens its live join's max age, groups that upstream gave up as `OLD` under a narrower budget are owed again even after `Delivered` folded across them (within the existing `MAX_RUNS` 4,096-run skipped bound documented on `track::Subscriber::poll_recv_group` at `rs/moq-net/src/model/track/subscriber.rs:344-346`), matching a cold relay.

Non-goals: public API or wire changes, re-offering drops already reported as final on the wire, or removing the `MAX_RUNS` bound (past 4,096 disjoint runs, the lowest runs intentionally retire just as for local stale skips).

## Plan

Decided 2026-12-22 (afk, `/quest-afk`): plan [moq-dev/moq#13129](https://github.com/moq-dev/moq/issues/13129) now while coordinating with draft PRs [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) and [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065), flagged `AFK (unsure)` on the import PR for `/quest-back` (alternative: leave `#13129` open until `#12828` lands, given low impact of a single stale group on mid-join widening and churn from both drafts).

Root cause verified on `origin/main` (`96e44f4713`):

- Handing out a newer group runs `Cursor::hand_out_with` (`rs/moq-net/src/model/track/cursor.rs:2845`) -> `Cursor::forget_past_budget` (`:2935`) -> `Cursor::forget_past_budget_locked` (`:2972`) -> `Delivered::fold_below` (`rs/moq-net/src/model/delivered.rs:200`), which counts every older gap below the fold floor as delivered.
- `Cursor::reoffer` (`rs/moq-net/src/model/track/cursor.rs:2405`) restores only runs saved in `Record::skipped` (`rs/moq-net/src/model/skipped.rs:21`), which records groups the reader itself skipped as stale. A run upstream gave up as `Hole::Old` lives only in the track's drop set (`state.data.drops.map`), so once folded it stays counted as delivered.
- `Record::rejudge` (`rs/moq-net/src/model/record.rs:192`) and `Reader::rejudge` (`rs/moq-net/src/model/resume/reader.rs:2190`) reopen pending/withdrawable stale drops and misses without removing folded keys from `Delivered`.
- `js/net` has the same behavior across `Subscriber::#forgetPastBudget` (`js/net/src/track.ts:6019`), `Delivered::foldBelow` (`js/net/src/delivered.ts:149`), `Subscriber::#reoffer` (`js/net/src/track.ts:6196`), `DropSet` (`js/net/src/drops.ts:137`), and `Reader::forgetPastBudget` / `forgetPast` (`js/net/src/resume.ts:3160`, `:3190`).

Implementation guidance:

- **Rust copy cursor and front reader**:
  - `Cursor::forget_past_budget_locked` (`rs/moq-net/src/model/track/cursor.rs:2972`) folds gaps based on clocks and successors (`TrackState::drifted_through` at `rs/moq-net/src/model/track/state.rs:2405`), so a newer group stream can fold a gap *before* the control stream delivers `SUBSCRIBE_OLD` for it. Handle both orderings:
    - When `Delivered::fold_below` closes gaps in `Cursor::forget_past_budget_locked`, record every closed undelivered gap that is not already covered by a final skip/drop (`state.gone_cover`) into the bounded skipped/given-up record (`Record::skipped`, capped at `crate::ledger::MAX_RUNS` by `Runs::bound` in `rs/moq-net/src/model/skipped.rs:39`) for both the copy cursor and the front's logical reader (`resume::Subscriber::forget_past_budget` / `forget_past` in `rs/moq-net/src/model/resume/subscriber.rs:290`, `:301`, plus `Cursor::hand_out_with_logical` at `rs/moq-net/src/model/track/cursor.rs:2836`). Use `Hole::Old`'s budget where `state.data.drops.map` already holds an `OLD` verdict, and the fold's budget where no verdict has arrived yet (or capture late-arriving `OLD` verdicts landing inside folded, never-handed-out gaps).
    - If an `OLD` verdict arrives after the fold (or with a different budget than the fold), ensure widening still respects `Hole::Old`'s budget (never reopening a group while the widened budget stays at or below the `OLD` budget, and reopening it once the budget exceeds it).
  - Ensure `Cursor::reoffer` / `Cursor::reowe` (`rs/moq-net/src/model/track/cursor.rs:2405`, `:2412`) removes widened spans from `Delivered` and re-owes them through the cache/miss path while never re-offering keys already reported as `Report::Final` on the wire.
- **JS parity (`js/net/src/`)**:
  - Mirror both orderings (fold-after-`OLD` and fold-before-`OLD`) in `Subscriber::#forgetPastBudget` (`js/net/src/track.ts:6019`): inspect closed undelivered gaps against `this.#state.drops` (`DropSet` in `js/net/src/drops.ts:137`), record `OLD` runs with their `maxAge` and not-yet-reported folded gaps with the fold budget (excluding final skips/drops) into the bounded `#skipped` table (`Subscriber::#boundSkips` at `js/net/src/track.ts:6189`, bounded by `MAX_RUNS`), reconcile late-arriving `OLD` verdicts against folded gaps, and propagate to resumed front readers (`js/net/src/resume.ts:3160`, `:3190`) so `Subscriber::#reoffer` (`js/net/src/track.ts:6196`) reopens them on widening.
- **Coordination with draft PRs**:
  - Draft PR [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) (`quest/0.22.0/sim-metamorphic-cache.md`) reworks nearby fold/drop code, introduces an `unasked` record for given-up groups (not present on `main`), and skips this bug via `Report::folded` in `rs/moq-net/tests/integration/cache_oracle/check.rs`. Target `main` as written; if `#12828` lands first, build on its given-up record instead of duplicating storage and remove the `Report::folded` skip.
  - Draft PR [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) (`quest/0.22.0/failover-one-track-spike.md`) plans deleting `rs/moq-net/src/model/resume/{fold,subscriber}.rs`, which would make the front-reader half throwaway while the `Cursor` half stays. Keep the front-reader change minimal so it drops cleanly if `#13065` lands, or omit it if that deletion lands first.
- **Verification**:
  - Standalone Rust and JS tests covering:
    1. Plain reader: upstream `OLD` group arrives before the fold, gets folded away, then max age widens past the `OLD` budget; group is owed again.
    2. Fold-before-`OLD`: newer group stream hands out and folds a gap before `SUBSCRIBE_OLD` arrives on the control stream, then max age widens past the `OLD` budget; group is owed again.
    3. Resumed reader: same scenarios across route copies.
    4. Widening that stays at or below the `OLD` budget does not reopen the group (both when `OLD` arrived before and after the fold).
    5. Already-delivered groups adjacent to the folded `OLD` run are not repeated.
    6. Drops already reported final on the wire are not re-offered.
    7. Bound on recorded runs (`MAX_RUNS`): many disjoint folded `OLD` runs stay bounded and intentionally retire the lowest runs past `MAX_RUNS`.
  - Once `#12828` lands, remove the oracle's `Report::folded` skip in `rs/moq-net/tests/integration/cache_oracle/check.rs` and verify it passes.

Public API: none. Wire: none.

## Closes

- [#13129](https://github.com/moq-dev/moq/issues/13129)

## Related

- [Metamorphic cache-transparency oracle and recovery branch reachability](/quest/0.22.0/sim-metamorphic-cache.md) - draft PR [moq-dev/moq#12828](https://github.com/moq-dev/moq/pull/12828) found this bug (`Report::folded` skip) and reworks nearby fold/drop code
- [Spike: one logical track per front instead of failover in every reader](/quest/0.22.0/failover-one-track-spike.md) - draft PR [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) plans deleting `resume/{fold,subscriber}.rs`, which would retire the front-reader half while keeping the cursor half
