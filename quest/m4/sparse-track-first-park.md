# [S] Profile and bound the first park and hand-out cost on a sparse track with pending fills

## Goal

A subscriber taking a group and reaching its first `Pending` on a sparse timed track with pending fills (`Sparse::new(timed(), 4096)` in `rs/moq-net/benches/track.rs`) scales without superlinear per-gap work, eliminating the multi-millisecond / 32.7M-instruction cliff observed during fixture construction and first park. Non-goals: regressing steady-state parked polling (~355 instructions).

## Plan

Imported 2026-12-02 from [moq-dev/moq#10392](https://github.com/moq-dev/moq/issues/10392) (`m4` optimization follow-up from [moq-dev/moq#10388](https://github.com/moq-dev/moq/pull/10388)).

While `#10388` reduced steady-state parked polling on `Sparse::new(timed(), 4096)` to ~355 instructions per call across 16 to 4,096 gaps, isolating the first `poll_recv_group` transition to `Pending` after taking a group still spent 3.68 ms and 32.7M user instructions (~8,000 instructions per gap), and constructing the sparse fixture by handing out arrivals took several seconds.

Guidance:

- Measure baseline instructions on `Sparse::new(timed(), 4096)` (single `poll_recv_group` to first `Pending`, plus fixture hand-out and `track_sparse_read`) before changing code, pinning to one core.
- Profile the active read over pending fills (hand-out and first transition to `Pending`) to identify the superlinear scan, fix it structurally, and add/update a benchmark covering the sweep over gap counts so regressions stay visible.

Public API: none. Wire: none.

## Closes

- [#10392](https://github.com/moq-dev/moq/issues/10392)
