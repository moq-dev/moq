# [S] Make moq-net track_fill scale linearly with missed runs

## Goal

`moq-net`'s `track_fill` scales linearly with missed runs by eliminating the `FillState::asking_from`, `Misses::promote`, and `Cursor` `window.lookups()` quadratic scans, verified by thorough invariant tests on the unrouted fill index and paired `swole bench` measurements with no public API or wire change.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12332](https://github.com/moq-dev/moq/issues/12332) (culprit: [moq-dev/moq#6171](https://github.com/moq-dev/moq/pull/6171)).

Today `track_fill` per-run cost more than doubles from 64 to 1,024 missed runs (`1r/64`: 22.5 µs/run vs `1r/1024`: 58.8 µs/run, making `track_fill[64r/1024]` take 3.36 s, the slowest benchmark in the Weekly suite). A prototype in [moq-dev/moq#12198](https://github.com/moq-dev/moq/pull/12198) (attached in `#12332`) cut `track_fill[*/1024]` by ~48% (~26 µs/run).

Approach:
- **`rs/moq-net/src/model/track/fill.rs`**: add an `unrouted: BTreeSet<(u64, u64)>` index keyed by `(group, fill_id)` so `FillState::asking_from` scans only candidate unrouted fills for `key` instead of all `self.pending`. Keep `unrouted` exact across split fills, wider `frame_end` displacements of a fill's last group, withdrawals, and removals (including checking `self.unrouted.is_empty()` in `FillState::is_empty()`).
- **`rs/moq-net/src/model/track/miss.rs`**: in `Misses::promote`, short-circuit when `unasked` is empty and `front_lapsed()` is `None`, and compute `self.allowance()` once per batch instead of recomputing it on every loop turn through `can_promote()`.
- **`rs/moq-net/src/model/subscription/window.rs` & `rs/moq-net/src/model/track/cursor.rs`**: add `Window::looking_up(&self, time: u64) -> bool` using `self.looking.range((time, 0)..=(time, u64::MAX))` so `Cursor`'s lookup loop stops rescanning `window.lookups()`.
- **Verification**:
  - Add thorough unit and invariant tests on `FillState::unrouted` covering split fills, wider `frame_end` displacement followed by withdrawal of the wider request (verifying the displaced prefix fill still serves matching requests), removal cleanup, and `is_empty()`.
  - Run paired `swole bench` on `track_fill` (`1r/64`, `1r/1024`, `64r/1024`) before and after to verify linear per-run cost and record the measurements in the PR.

Public API: none. Wire: none.

## Closes

- [#12332](https://github.com/moq-dev/moq/issues/12332)
