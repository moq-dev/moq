# [M] Reopen folded OLD runs and floor-skipped groups when widening Max Delay

## Goal

Close [#13129](https://github.com/moq-dev/moq/issues/13129), [#13531](https://github.com/moq-dev/moq/issues/13531), and [#13620](https://github.com/moq-dev/moq/issues/13620) across `rs/moq-net` and `js/net`:

- When a reader's budget fold (`Cursor::forget_past_budget` in Rust, `Subscriber.#forgetPastBudget` in JS) folds gaps below a delivered group into `delivered`, preserve any upstream `SUBSCRIBE_OLD` runs inside those closed gaps (`Hole::Old { max_age: Some(budget), .. }` in Rust, `{ reason: "old", maxAge }` in JS) in `Record::skipped` (on both the copy's reader and the front's logical reader) with each run's judged budget so widening a live join's `Max Delay` (legacy `moq-lite-07` wire `Max Age`) reopens and delivers those groups just as a cold relay does. A wider second viewer gets every group its max age covers, even when the track finishes just after it joins.
- In `rs/moq-net` (Rust-only; `js/net`'s `track.ts` and `resume.ts` have no equivalent resumed-feed cache floor), when a reader skips groups below a resumed feed's floor (`TrackState::cache_floor`) and later widens its `Max Delay` to unlimited (`Duration::MAX`), reopen and deliver those floor-skipped groups just as a fresh unlimited reader does (unless past the track's `max_age`).

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) and zero wire changes; ordered reads (`ordered == true`) still never go back or reopen past groups; write standalone deterministic Rust and JS regression tests directly (do not reference or depend on any unmerged cache-oracle branch).

## Plan

### Root cause

- In `rs/moq-net`, `Record::skipped` (`rs/moq-net/src/model/record.rs:37`, `Skipped` in `rs/moq-net/src/model/skipped.rs`) is populated only by `Cursor::skip` (`rs/moq-net/src/model/track/cursor.rs:2407`) when a cursor skips a cached or arriving group as stale itself (and forwarded to a front's `Record::skipped` via `Skipped::forward` at `rs/moq-net/src/model/resume/reader.rs:1508,1563` and `rs/moq-net/src/model/resume/subscriber.rs:245`).
- An upstream `SUBSCRIBE_OLD` verdict (for example, `SUBSCRIBE_OLD 1000..1001` with a 5 s budget) is recorded only in the track's drop set (`state.data.drops.old` / `state.data.drops.map` in `rs/moq-net/src/model/track/drops.rs:212-222` as `Hole::Old { max_age: Some(budget), .. }` in `rs/moq-net/src/model/track/hole.rs:20-29`).
- When a viewer joins live with a 5 s `Max Delay` (legacy `moq-lite-07` wire `Max Age`) through a relay already holding group `2000`, upstream answers `SUBSCRIBE_OLD 1000..1001` (5 s), the relay hands out `2000` and `6000`, and group `14000` then arrives 5 s past them. Handing out `14000` runs `Cursor::hand_out_with` (`rs/moq-net/src/model/track/cursor.rs:2903-2921`) and `resume::Subscriber::forget_past_budget` / `forget_past` (`rs/moq-net/src/model/resume/subscriber.rs:306-403`) -> `Cursor::forget_past_budget` (`cursor.rs:2993-3078`) -> `Delivered::fold_below` (`rs/moq-net/src/model/delivered.rs:216`).
- Because the live join's range already covered `1000`, `Delivered::fold_below` counts `1000..1001` as handed out in `delivered` without marking it `unjudged`. When the viewer later widens or drops its `Max Delay`, neither `Cursor::reoffer` (`cursor.rs:2486`) nor `resume::Reader::poll_first` (`rs/moq-net/src/model/resume/reader.rs:1539-1541`) sees `1000..1001` in `Record::skipped`, so the warm relay never reopens or refetches `1000` while a cold relay (whose reader never handed out `2000` and never folded) offers `1000` again.
- `js/net` mirrors the same structure: `Subscriber.#forgetPastBudget` (`js/net/src/track.ts:6137-6170`) and `resume` `forgetPastBudget` / `forgetPast` (`js/net/src/resume.ts:3209-3274`) call `Delivered.foldBelow` (`js/net/src/delivered.ts:155`), while upstream `SUBSCRIBE_OLD` runs live only in `this.#state.drops` (`reason === "old"` with finite `maxAge`) and never enter `this.#skipped` (`js/net/src/track.ts:6325-6372`) or the front's `#shell.skipped` (`js/net/src/resume.ts:1055`, `js/net/src/track.ts:8287`).
- Separately, in `rs/moq-net` ([#13531](https://github.com/moq-dev/moq/issues/13531)), `TrackState::stale` (`rs/moq-net/src/model/track/state.rs:2313-2316`) returns `Stale::Budget` (`rs/moq-net/src/model/track/expiry.rs:5-11`) when `key < self.cache_floor(budget)` (`state.rs:2468`), where `cache_floor` applies `live_floor` to every finite budget (`budget != Duration::MAX`) but returns `0` for an unlimited reader (`Duration::MAX`). In `Cursor::write_off_stale` (`rs/moq-net/src/model/track/cursor.rs:3917-3930`), a track with a `max_age` bound (`drift.bound`) treats any `drift.budget.at(key) >= bound` verdict as final and removes `key` from `Record::skipped` instead of keeping floor-skipped keys reofferable; moreover, `Cursor::reoffer` (`cursor.rs:2486`, `:3380`, `:3624`) and `resume::Reader::poll_first` (`rs/moq-net/src/model/resume/reader.rs:1539-1541`) widen against the clamped budget rather than `Drift::asked` (`expiry.rs:20`), so once a finite reader's budget reaches or exceeds `max_age` (directly or via an intermediate widening), widening to unlimited (`Duration::MAX`) never reopens groups skipped below `live_floor`. `js/net` (`track.ts`, `resume.ts`) has no equivalent resumed-feed cache floor.

### 1. Reproduce with standalone deterministic failing regression tests

Add failing regression tests before changing production code (no dependency on unmerged oracle code):

- **Rust integration test (`rs/moq-net/tests/integration/widened_max_age.rs`) and model unit tests (`rs/moq-net/src/model/track/test.rs`, `rs/moq-net/src/model/resume/test.rs`)**:
  - Exact scenario of [#13129](https://github.com/moq-dev/moq/issues/13129): publisher holds groups `1000`, `2000`, `6000`; relay is warmed with group `2000`; viewer joins live with a 5 s `Max Delay` (legacy lite-07 `Max Age`), receives `SUBSCRIBE_OLD 1000..1001` (5 s) from upstream while the relay hands out `2000` and `6000`; publisher then produces group `14000` (5 s past them) so handing out `14000` folds below `2000` (`Delivered::fold_below`); viewer then widens/drops its `Max Delay` limit. Assert the warm relay reopens and delivers group `1000` (matching a cold relay).
  - Unit tests covering single-copy (`Inner::Plain` and single-copy `resume::Reader::take_unordered` fast path) and multi-copy front (`Inner::Resume` `forget_past_budget` / `forget_past`) readers, plus a non-widening update (confirming `1000` stays closed when the updated budget is still `<=` the `Hole::Old` budget) and an ordered read (confirming ordered readers never reopen past groups).
  - Scenario of [#13531](https://github.com/moq-dev/moq/issues/13531) in `rs/moq-net/src/model/track/test.rs` and `rs/moq-net/src/model/resume/test.rs`: on a track with a finite `max_age` bound and a resumed feed setting `live_floor`, a finite reader whose budget reaches or exceeds `max_age` (either initially or via an intermediate finite widening) skips cached groups below `live_floor` and later widens `Max Delay` to unlimited (`Duration::MAX`). Assert those floor-skipped groups reopen and are delivered (matching a fresh unlimited reader) when not past `max_age`, while groups skipped for `Stale::MaxAge` or drift at the `max_age` bound stay final and widening only to a larger finite budget does not reopen floor-skipped groups.
- **JS integration and unit tests (`js/net/src/lite/widened_max_age.test.ts`, `js/net/src/track.test.ts`)**:
  - Mirror the deterministic warm-relay and direct/resume `Subscriber` tests in TypeScript, confirming widening `Max Delay` after `#forgetPastBudget` reopens the folded `old` run and delivers group `1000`.
  - Cover [#13620](https://github.com/moq-dev/moq/issues/13620) (found during [#13611](https://github.com/moq-dev/moq/pull/13611)): a wider second viewer joins and the track finishes just after it joins, confirming it receives every group its max age covers. Retest [#13620](https://github.com/moq-dev/moq/issues/13620) after [#13632](https://github.com/moq-dev/moq/pull/13632) (`drop-lite-07-min-age.md`) lands; if it still fails with a root cause distinct from folded `SUBSCRIBE_OLD` runs, split it out into a separate issue/PR rather than overloading this fix.

### 2. Preserve folded `Hole::Old` runs and floor-skipped groups in `Record::skipped` (`rs/moq-net`)

- **`rs/moq-net/src/model/skipped.rs`**:
  - Expose a range-insert method on `Skipped` (building on `Skipped::insert_run` at line 54) that records a `RangeInclusive<u64>` with its judged `Duration` without overwriting any already-recorded narrower budget on overlapping keys, preserving `Runs::bound` (`MAX_RUNS`).
- **`rs/moq-net/src/model/track/cursor.rs`, `subscriber.rs`, `rs/moq-net/src/model/resume/reader.rs`, `subscriber.rs`**:
  - Thread `&mut Skipped` alongside `&mut Delivered` through the fold pipeline: `Cursor::forget_past_budget` / `forget_past_budget_locked` (`cursor.rs:2993-3078`), `Cursor::hand_out_with` / `hand_out_with_logical` (`cursor.rs:2892-2921`), `track::Subscriber::take_with_logical` / `hand_out` / `forget_past_budget` (`subscriber.rs:787,804,943,952`), and `resume::Reader::take_unordered` / `resume::Subscriber::take_unordered` / `forget_past_budget` / `forget_past` (`resume/reader.rs:1376`, `resume/subscriber.rs:205,306-403`).
  - In `Cursor::forget_past_budget_locked` (which already holds `&TrackState`), inspect the gaps in `delivered.gaps(prev..until)` before `delivered.fold_below(until, judged)` closes them: when `!state.data.drops.old.is_empty()` (O(1) fast path when no stale drops exist), intersect each closed gap with `state.data.drops.map` for every `Hole::Old { max_age: Some(budget), .. }` (`hole.stale_budget()`), clip each matching run to the gap, and record it with `budget` in that reader's `Skipped` (both the copy's `Record::skipped` and, when folding `logical_delivered`, the front's `logical.record.skipped`, skipping ordered reads where `pass_below` already closed the prefix).
  - Verify that on a subsequent `Max Delay` widening, `resume::Reader::poll_first` (`resume/reader.rs:1539-1541`) and `Cursor::reoffer` -> `Cursor::reowe` (`cursor.rs:2486-2527`) remove the reopened run from `delivered` and `written_off`, reopen `misses` so upstream is re-queried when the group is not cached, clear unreported stale `pending` entries, and deliver the group, while `Record::reofferable` (`rs/moq-net/src/model/record.rs:1043`) protects these entries from `Fold::Immutable` and `Fold::Retire`.
- **`rs/moq-net/src/model/track/expiry.rs`, `state.rs`, `cursor.rs`, `rs/moq-net/src/model/skipped.rs`, `rs/moq-net/src/model/resume/reader.rs` ([#13531](https://github.com/moq-dev/moq/issues/13531))**:
  - Distinguish floor verdicts from drift verdicts (`Stale::Floor` alongside `Stale::Budget` and `Stale::MaxAge` in `expiry.rs:5-11`, returned by `TrackState::stale` at `state.rs:2313-2316` when `key < self.cache_floor(budget)`).
  - In `Cursor::write_off_stale` (`cursor.rs:3917-3930`), do not drop `Stale::Floor` keys as final when `drift.budget.at(key) >= bound`; keep them reofferable for a reader that widens `Drift::asked` (`expiry.rs:20`) to unlimited (`Duration::MAX`, where `cache_floor` drops to `0`), while keeping `Stale::MaxAge` and `Stale::Budget` verdicts at `bound` final.
  - Update `Skipped`, `Cursor::reoffer` (`cursor.rs:2486`, `:3380`, `:3624`), and `resume::Reader::poll_first` (`resume/reader.rs:1539-1541`) so widening the unclamped `Drift::asked` (and front `self.budget()`) to `Duration::MAX` reopens floor-skipped runs without reopening `Stale::Budget` runs already judged at `bound` or `Stale::MaxAge` runs.

### 3. Mirror in `js/net`

- **`js/net/src/track.ts`, `js/net/src/resume.ts`, `js/net/src/internal.ts`**:
  - Add a range skip helper alongside `Subscriber.#skip` (`js/net/src/track.ts:6325-6339`) that records a `[start, end)` run with its judged `budget` without overwriting any narrower existing entry and enforces `#boundSkips()` (`MAX_RUNS`).
  - Thread a skip callback (or `#skipped` target) through `#shell` (`js/net/src/resume.ts:1055`, `js/net/src/track.ts:8287`) and `hooks.forgetPastBudget` (`js/net/src/internal.ts:945,1856`, `js/net/src/track.ts:8083`, `js/net/src/resume.ts:3209-3274`).
  - In `Subscriber.#forgetPastBudget` (`js/net/src/track.ts:6137-6170`), before `delivered.foldBelow(forget, terms.ranges)` closes `prev..forget`, intersect the closed gaps with `this.#state.drops` for runs where `reason === "old" && maxAge !== undefined` and record each clipped run with its `maxAge` budget into both the copy's `#skipped` and (when folding a front's `delivered`) the front's `#shell.skipped`.
  - Verify `Subscriber.#reoffer` (`track.ts:6341-6372`) and `resume` `#shell.reoffer` (`resume.ts:1801,3638`) remove the reopened run from `delivered`, clear `#givenUp`, insert into `#unjudged`, and refetch/deliver the group on widening.

### 4. Verification

- Confirm the new Rust and JS regression tests fail before the fix and pass after.
- Run `just check`, `just api-diff --deny`, and `just test interop --all`.

Public API: none (behavior-only bug fix). Wire: none.

## Required

- [Stop using Min Age on moq-lite-07 and delete relay join-placement state](/quest/0.22.0/drop-lite-07-min-age.md) - removes per-`Min Age` relay join-placement state in `cursor.rs`, `resume/`, and `js/net` before changing live-join fold reopening

## Closes

- [#13129](https://github.com/moq-dev/moq/issues/13129)
- [#13531](https://github.com/moq-dev/moq/issues/13531)
- [#13620](https://github.com/moq-dev/moq/issues/13620)

## Related

- [Remove wire Min Age, rename subscriber Max Age to Max Delay, and replace Delay with Delivery](/quest/0.23/remove-wire-min-age.md) - renames the subscriber live-join `Max Age` wire field to `Max Delay` on `moq-lite-08-wip`
