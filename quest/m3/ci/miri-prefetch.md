# [S] Miri checks moq-net's frame batch through its own module

## Goal

`just rs miri` finishes well inside Nightly's 55-minute `Test` step, with Miri still covering every `unsafe` block in moq-net's group read path. `Prefetch` and its `MaybeUninit` `Batch` move out of `rs/moq-net/src/model/group.rs` into a module of their own with focused tests, and `sh/rs/miri.sh`'s epoch pass selects only that module instead of all of `model::group::`.

## Plan

Found 2026-12-02 by the triage of Nightly [46804888103](https://github.com/moq-dev/moq/actions/runs/46804888103) (`8d36b4c11a`): `Tests (rs miri)` timed out at 94 of the epoch pass's 114 tests. Every moq-net test process loads the crate under Miri first, about 60 seconds on the runner, and `model::group::` now selects 101 tests. [moq-dev/moq#10080](https://github.com/moq-dev/moq/pull/10080) fixed the same timeout for `path::` on 11-30 by selecting only the module holding the unsafe, and noted the margin stayed thin.

The unsafe lives only in `Prefetch` (`group.rs`, `struct Prefetch` and `struct Batch`): `take`'s `assume_init_read`, `inflate`'s `assume_init_mut` and its failure path's `assume_init_drop`, `buffered`'s `assume_init_ref`, and `Batch`'s `Drop`. Each needs a test in the new module that reaches it, including an inflate that fails mid-batch and a batch dropped partly taken (today's `drop_with_partial_batch`). The tests that exercise the batch through a group consumer (`read_frame_crosses_prefetch_batches`, the `a_batch_*` and inflation tests) may stay in `group.rs`; the new module's tests drive `Prefetch` directly.

Decided 2026-12-02 (maintainer, /quest-plan): ✅ isolate `Prefetch` in its own module and have Miri run only that module (rejected: narrowing `miri.sh`'s filter to group tests named batch, prefetch, or inflate, which a new test reaching the unsafe without those words would silently skip).

Agent: m3, in the ci epic, since miri is weekly signal-only work.

Public API: none. Wire: none.

## Related

- [Scheduled CI passes on main](/quest/m3/ci/nightly/README.md) - the 12-02 triage that found it
