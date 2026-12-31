# [S] Fix LiveBack pre-SUBSCRIBE_OK loss, Past::holder soundness, and Lane::time_start in Rattle

## Goal

Fix the three verified data-loss and cache-honesty bugs in `rattle/track_reader` and `rattle/fetch_coalesce` ahead of [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md), with deterministic regression tests proving each bug fails before and passes after the fix:

1. **`Start::LiveBack` silent data loss before `SUBSCRIBE_OK` (`rattle/track_reader/src/past.rt:338-341, 587-594, 870-948`):** Groups arriving before `SUBSCRIBE_OK` on a live `Start::LiveBack(D)` pull are preserved until `from` resolves rather than detached/released and silently marked done by `Past::settle()`.
2. **Unsound `Start::Time(t)` resolution in `Past::holder` (`rattle/track_reader/src/past.rt:819-832`):** `Past::holder(t)` resolves locally only at a proven boundary (`key == t`, `State::Complete { end_ts: None }` with done gap, `State::Complete { end_ts: Some(end) }`, or upstream-proved `time_start`), never serving an open/streaming or `Incomplete` group whose `end_ts` is unknown (`AGENTS.md` cache honesty invariant).
3. **Inverted interval check in `Lane::time_start` (`rattle/fetch_coalesce/src/lanes.rt:110-121`):** Fix `t <= asked && (self.at <= t || asked < self.at)` to `(self.at <= t && t <= asked) || (asked <= t && t <= self.at)` so `t < asked < self.at` never skips earlier groups and `asked < t < self.at` resolves shared readers immediately.

Non-goals: writing full 64-bit Rattle MIR soundness proofs across all of `Past` and `InFlight` (scoped separately in [rattle-past-and-coalescer-proofs.md](/quest/0.23.x/rattle-past-and-coalescer-proofs.md)); modifying legacy `rs/moq-net/src/model/*`.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` bug-hunt audit): ✅ fix these three Rattle core data-loss and cache-honesty bugs in `0.23` ahead of `cutover-rs.md` (rejected: deferring behind `0.23.0` cutover; patching legacy `rs/moq-net`).

### Steps

1. **`rattle/track_reader/src/past.rt` (`Start::LiveBack` buffering before `SUBSCRIBE_OK`):**
   - In `Past::next_stream` (`past.rt:846-875`) and `Past::next_ready` (`past.rt:877-897`), return `None` early (or re-queue without detaching/releasing) when `self.from.is_none() && matches!(self.start, Start::LiveBack(_))`, mirroring the existing `Start::Time(t)` preservation path so groups arriving out of order before `SUBSCRIBE_OK` remain available once `from` resolves.
2. **`rattle/track_reader/src/past.rt` (`Past::holder` cache boundary check):**
   - At `past.rt:819-832`, restrict the `self.is_probed || self.ledger.is_done(key + 1, t + 1)` fallback to proven boundaries (`key == t` or `matches!(state, Some(State::Complete { end_ts: None }))`). Never resolve `Start::Time(t)` to an open `self.streaming` group (`state == None`) or an `Incomplete(_)` group in `self.first` before its `end_ts` is known (matching `rattle/group_cache/src/resolve.rt:87`).
3. **`rattle/fetch_coalesce/src/lanes.rt` (`Lane::time_start`):**
   - Replace line 118's `Start::Time(asked) if t <= asked && (self.at <= t || asked < self.at)` with `Start::Time(asked) if (self.at <= t && t <= asked) || (asked <= t && t <= self.at)`.
4. **Regression tests & MIR refresh:**
   - Add unit/scenario tests in `rattle/bridge_cases/tests/` and `rattle/cache_cases/tests/` covering:
     - `Start::LiveBack` on a scale-less track where Group 80 arrives and completes before `SUBSCRIBE_OK(start = Some(80))` + `End`, asserting Group 80 is delivered (zero silent drops).
     - Shared `Start::Time(10)` + `Start::Time(20)` readers where open Group 10 (`end_ts = 15`) and Group 25 (`prev = 10`) arrive while Group 10 is still open, asserting Reader B (`Time(20)`) does NOT serve Group 10.
     - `Lane::time_start` with `asked = Time(20)`, `self.at = 30`: `time_start(12) == None` (no skip of Group 10) and `time_start(25) == Some(30)` (resolves immediately).
   - Refresh and upload affected MIR (`snek prove --write` + `snek upload` for affected packaged crates), then run `just rattle`, `just rattle-rust`, and `just check`.

Public API: none. Wire: none.

## Role

- advice - Rattle core state machines in `moq-net-redesign`

## Related

- [Prove track_reader Past, fetch_coalesce InFlight, and Shard::live_back in Rattle MIR](/quest/0.23.x/rattle-past-and-coalescer-proofs.md) - follows up with full 64-bit MIR soundness specs covering these functions

## Hosts

- linux - proving and uploading Rattle MIR runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
