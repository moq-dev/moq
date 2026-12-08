# [S] Add proptest state-machine verification for jitter

## Goal

`rs/moq-mux` verifies `jitter.rs` (and its MoQ-layer TS handoff/release invariants) with seeded `proptest` property tests covering randomized arrival jitter, stalls/pauses, clock drift, timeline restarts, and stitched handoffs across multiple tracks, catching invariant violations that hand-picked unit tests miss.

Non-goals: pure-TS `Schedule`, `Demux`, `Step`, and `SI` property models (migrated to [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)).

## Plan

Amended 2026-12-07 (maintainer, `/quest-plan` on `kodecs-mpegts`): ✅ migrated the pure-TS `schedule.rs` and `import.rs`/`step.rs`/`si.rs` property models to [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220), keeping `jitter.rs` here.

`proptest` is already a dev-dependency in `rs/moq-mux/Cargo.toml`, yet `jitter.rs` has no randomized property tests.

Implementation guidance:
- **`jitter.rs` property model**: generate randomized arrival jitter, stalls/pauses, clock drift, timeline restarts, and stitched handoffs across multiple tracks; assert monotonic release deadlines per generation, bounded buffering, and deterministic ordering across skewed arrivals.
- Keep `proptest` cases fast for PR runs (with larger case counts available via env var for Nightly).

Public API: none. Wire: none.

## Related

- [Adopt kodecs-mpegts in moq-mux and drop mpeg2ts](/quest/0.22.x-later/kodecs-mpegts.md) - pure-TS property models moved to `moq-dev/kodecs#220`
- [Prune and consolidate rs/moq-mux and test/ts suites](/quest/m4/prune-tests/moq-mux-ts.md) - model/property tests allow deleting narrow overlapping per-bug tests
