# [S] Reuse per-slot scratch collections in moq-mux ts Schedule::padded

## Goal

`Schedule::padded` in `rs/moq-mux/src/container/ts/schedule.rs` reuses per-slot scratch collections on `Schedule` and pre-sizes its output vectors, eliminating per-25ms-slot heap allocations and mmap-threshold allocator swings during CBR (`--rate`) MPEG-TS export.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#10958](https://github.com/moq-dev/moq/issues/10958)):
- ✅ Plan in `0.24.0` waiting on active `schedule.rs` PRs [moq-dev/moq#10987](https://github.com/moq-dev/moq/pull/10987) and [moq-dev/moq#10980](https://github.com/moq-dev/moq/pull/10980) (rejected: closing as non-relay micro-optimization).

Implementation guidance:
- Currently `rs/moq-mux/src/container/ts/schedule.rs:1588-1695` runs at 40 Hz (`SLOTS_PER_SECOND = 40`) for CBR MPEG-TS exports and allocates fresh `lanes: Vec<VecDeque<usize>>`, `lane_by_pid: FxHashMap`, `occupancy: FxHashMap`, `removals: Vec`, `ready: BinaryHeap`, `waiting: BinaryHeap`, per-position `passed: Vec` (line 1693 inside `while position < count`), and unreserved `out.{packets,units,positions,charges}` on every slot (~300 KB at 100 Mb/s, which forced `mallopt(M_MMAP_THRESHOLD, 32 << 20)` in `rs/moq-mux/benches/ts_schedule.rs:25-37` to avoid a 5x allocator swing on ARM).
- Move the temporary scratch structures onto `Schedule` (clearing and reusing capacity each slot) and pre-size output vectors using the slot's packet count.
- Measure before and after on `rs/moq-mux/benches/ts_schedule.rs` and verify bit-identical MPEG-TS output across existing tests.

Public API: none (private to `rs/moq-mux/src/container/ts/schedule.rs`). Wire: none.

## Waiting

- moq-dev/moq: [moq-dev/moq#10987](https://github.com/moq-dev/moq/pull/10987) (`quest/m3/ts-si-grid`) and [moq-dev/moq#10980](https://github.com/moq-dev/moq/pull/10980) (`psi-and-tstd`) are actively modifying `rs/moq-mux/src/container/ts/schedule.rs`. Check both merged into `main`, then delete this item.

## Closes

- [#10958](https://github.com/moq-dev/moq/issues/10958)
