# [XS] Assert reader key-set agreement after Misses::chase

## Goal

Debug builds assert that a `moq-net` reader's `Misses` key sets agree after every `Misses::chase`, after resolving or explaining the existing overlap where a group is reported `Old` and then delivered.

Non-goals: merging `Misses` (or `Record`, `Delivered`, or JS `track.ts`) into one `RangeMap<u64, Key>` now, which is deferred until the failover spike in [moq-dev/moq#12980](https://github.com/moq-dev/moq/pull/12980) settles.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12931](https://github.com/moq-dev/moq/issues/12931)):
- ✅ Add a `debug_assertions` invariant checking `Misses` key-set agreement after every `Misses::chase`, resolving or explaining the existing `Old`/delivered overlap first, and defer the full `[L]` merge into one state per key until the failover spike in [moq-dev/moq#12980](https://github.com/moq-dev/moq/pull/12980) settles (rejected: planning the full `[L]` merge now; closing).

Verified evidence:
- `Misses` (`rs/moq-net/src/model/track/miss.rs:70-127`) tracks reader state across separate sets (`wanted`, `asked`, `unasked`, `lapsed`, `filled`, `given_up`, `skipped`, `stale`, `refused`, `deferred`, `judged`), updated through `Misses::chase` (`:2386`).
- A probe across 1,735 track, resume, broadcast, and origin tests (658 reaching `chase`) found `wanted == asked ∪ unasked ∪ lapsed`, `skipped` and `stale` always disjoint subsets of `given_up`, and three existing overlaps: `asked`/`filled` (2 tests), `given_up`/`refused` (2 tests), and `asked`/`given_up` (1 test, where a reader reported group 5 as `Old`, kept its fill open, and later handed out group 5, hidden only by the wire publisher).

Guidance:
1. Inspect each of the three observed overlaps (`asked`/`filled`, `given_up`/`refused`, and `asked`/`given_up`). Fix the bug where a group reported `Old` remains in `asked` and is later delivered (and any other unintended overlap) with a regression test; if any overlap is an intentional transient state, document why in code and express the exact true invariant.
2. Add a `#[cfg(debug_assertions)]` check called at the end of `Misses::chase` asserting the set partition and subset invariants (`wanted` vs `asked`/`unasked`/`lapsed`, `skipped`/`stale` disjoint inside `given_up`, disjointness against `filled`/`refused`/`given_up`, and `holders`/`joins` consistency).
3. Verify across the full debug `moq-net` test suite (`just test rs`, `just ci`).

Public API: none. Wire: none.

## Closes

- [#12931](https://github.com/moq-dev/moq/issues/12931)

## Related

- [Deliver cached two-group spans whole on moq-transport-22](/quest/0.22.0/transport-22-cached-span-delivery.md) - also edits `rs/moq-net/src/model/track/miss.rs`
- PR [moq-dev/moq#12980](https://github.com/moq-dev/moq/pull/12980) (`failover-one-track-spike`), PR [moq-dev/moq#12197](https://github.com/moq-dev/moq/pull/12197) (subscribe proofs), issues [moq-dev/moq#10821](https://github.com/moq-dev/moq/issues/10821) and [moq-dev/moq#10822](https://github.com/moq-dev/moq/issues/10822)
