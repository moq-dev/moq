# [M] Sparse reader hand-outs and first park scale independently of remembered gaps

## Goal

A sparse reader's hand-outs (`track_sparse_read`, `track_gap_flush`) and first transition to `Pending` (`Sparse::new(..., 4096)` in `rs/moq-net/benches/track.rs`) scale independently of the number of remembered gaps for both timed and untimed tracks, reclaiming the quadratic setup cost in Weekly `rust-track` CI without regressing steady-state parked polling (~355 instructions).

## Plan

Imported 2026-12-02 from [moq-dev/moq#10392](https://github.com/moq-dev/moq/issues/10392) (`m4` optimization follow-up from [moq-dev/moq#10388](https://github.com/moq-dev/moq/pull/10388)) and folded with [moq-dev/moq#12388](https://github.com/moq-dev/moq/issues/12388) on 2026-12-17.

Decided 2026-12-17 (maintainer, /quest-import): ✅ Fold `#12388` into `sparse-track-first-park.md` and move it from `quest/m4/` to `quest/0.22.0/` because the O(gaps) per-hand-out walk makes fixture construction O(gaps²) and burns ~7 min of Weekly `rust-track` CI (rejected: Close as duplicate of `#10392`, standalone quest).

Baseline evidence:

- After `#10388` reduced steady-state parked polling on `Sparse::new(timed(), 4096)` to ~355 instructions across 16–4,096 gaps, the first `poll_recv_group` transition to `Pending` after taking a group still spent 3.68 ms / 32.7M instructions (~8,000 instructions/gap).
- `swole bench` on `main` (`b35c614d67`, Linux x86_64) measured O(gaps) per hand-out across both timed and untimed sparse tracks: `track_sparse_read::timed[16]` 40.6 µs, `[256]` 679 µs, `[4096]` 11.7 ms; `track_sparse_read::untimed[4096]` 4.3 ms; `track_gap_flush[16]`/`[256]`/`[4096]` 32 µs / 417 µs / 4.5 ms. On `azure-arm`, `track_gap_flush[4096]` spent 243 s and the two `track_sparse_poll::timed[4096]` cases spent 89 s each ([moq-dev/moq#12198](https://github.com/moq-dev/moq/pull/12198)).

Guidance:

- Measure baseline instructions and wall time on `track_sparse_read` (timed and untimed), `track_gap_flush`, and `Sparse::new(timed(), 4096)` first park before changing code, pinned to one core.
- Profile the active read and hand-out over pending fills and remembered gaps, eliminate the O(gaps) walk structurally, and ensure the gap-count sweep benchmarks cover hand-out, gap flush, and first park so slope regressions stay visible.

Public API: none. Wire: none.

## Closes

- [#10392](https://github.com/moq-dev/moq/issues/10392)
- [#12388](https://github.com/moq-dev/moq/issues/12388)
