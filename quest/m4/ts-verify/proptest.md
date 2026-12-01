# [M] Add proptest state-machine verification for TS schedule, import, and jitter

## Goal

`rs/moq-mux` verifies the core MPEG-TS state machines (`schedule.rs`, `import.rs`/`step.rs`/`si.rs`, and `jitter.rs`) with seeded `proptest` property tests covering randomized combinations of packet chunking, loss, duplicates, 33-bit PCR/PTS wraps, PMT/PAT revisions, clock steps, pauses, and varying multiplex rates, catching invariant violations that hand-picked unit tests miss.

## Plan

`proptest` is already a dev-dependency in `rs/moq-mux/Cargo.toml:66`, yet none of `schedule.rs` (4.4k LOC), `import.rs` (11.9k LOC), `step.rs`, `si.rs`, or `jitter.rs` (3.8k LOC) have randomized property tests.

Implementation guidance:
- **`schedule.rs` property model**: generate randomized PIDs, bitrates, frame sizes/bursts, audio packing, PMT revisions, and `mux_rate` values; assert T-STD buffer bounds (`TB`/`MB`/`EB`/`B`/`TBsys`/`Bsys`), byte conservation, monotonic PCRs within +/-500 ns of byte position, valid CC progression, and PAT/PMT cadence <= 500 ms.
- **`import.rs` / `step.rs` / `si.rs` property model**: generate valid TS streams subjected to arbitrary byte chunking, packet drops, packet duplicates, 33-bit PCR/PTS wraps, mid-stream PMT revisions/PID moves, and flagged/unflagged clock steps; assert chunk-size invariance, bounded memory, and monotonic output timestamps per identity.
- **`jitter.rs` property model**: generate randomized arrival jitter, stalls/pauses, clock drift, timeline restarts, and stitched handoffs across multiple tracks; assert monotonic release deadlines per generation, bounded buffering, and deterministic ordering across skewed arrivals.
- Keep `proptest` cases fast for PR runs (with larger case counts available via env var for Nightly).

Public API: none. Wire: none.

## Related

- [Prune and consolidate rs/moq-mux and MPEG-TS tests](/quest/m4/prune-tests/moq-mux-ts.md) - model/property tests allow deleting narrow overlapping per-bug tests
