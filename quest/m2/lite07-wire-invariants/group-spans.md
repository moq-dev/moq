# [S] Prove lite-07 group spans and timestamps or fix counterexamples

## Goal

In `rs/moq-net`, `moq-lite-07` `[Group Start, End)` spans never overlap, frame timestamp deltas are unsigned, reconstructed timestamps are nondecreasing and below `2^61` (valid variable-cadence deltas such as `100, 140, 150` with deltas `40, 10` are accepted), and scale conversions never overflow or reorder groups. Each invariant is proved at code level with `kio::model` or Verus, or refuted with a concrete counterexample that is fixed (when small and non-breaking) or tracked in a reproducible fix quest before [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire.

Non-goals: the other three wire-invariant families (sibling quests in this epic); varint Kani proofs, which stay in [codec-kani](/quest/m4/codec-kani.md).

## Plan

Unblocked per the epic's 2026-11-30 split: this family checks timestamp arithmetic and group spans, not the track accounting [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) rewrites. #9961 rewrites the `track::Producer` entry points (`append_group`, `create_group`, new `drop_to`/`skip_to`) and moves the `first_frame` rescale, but every new group still passes `track::Neighbors::admit` and `group::Producer::finish_at`'s `check_end`, and skips and drops create no spans. Keep proof harnesses outside `src/model/track.rs`; a counterexample fix that has to edit `track.rs` or `first_frame` merges main after #9961 lands (or files the fix quest requiring [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md)) rather than racing it.

Scope: `src/time.rs`, `src/model/time.rs` (`Timestamp`, `Timescale`, `MAX_TIMESTAMP`, scale conversion), `src/model/group.rs` (frame timestamps and `finish_at` ends), `src/lite/group.rs` (encoding and decoding deltas and `Group Start`), and `Neighbors::admit` in `src/model/track.rs`. Follow the epic's [shared decisions and guidance](/quest/m2/lite07-wire-invariants/README.md) (tools, counterexample handling, `kio::model`/Verus setup).

Checks to state and prove:
- Scale conversion and delta reconstruction are total and monotone on their accepted domain (Verus fits this arithmetic). `lite-07` encodes unsigned deltas in the negotiated varint form (`coding::varint::Form`); zigzag applies only to `lite-05/06` compatibility.
- On ingest, a decoder fed any peer bytes either rejects them or yields nondecreasing timed-frame timestamps below `2^61` and a group end no earlier than its last frame. A scale-less frame inherits its group key, which may be at or above `2^61` (`Timestamp::received`), so prove separately that every such key encodes.
- Span non-overlap is a publisher obligation: prove first-party publishers keep it, and that a receiver handed overlapping spans by a hostile peer stays safe (no panic, bounded work, only that broadcast affected). Today `Neighbors::admit` compares only starts and `check_end` only the group's own start and frames, so a group finished with `finish_at(200)` after starting at `100` does not stop a successor starting at `150`: confirm or refute that counterexample first.
- This child owns creating `rs/moq-net/verify-verus/`, the shared Verus package the epic's guidance names. The wire bounds child ([moq-dev/moq#10074](https://github.com/moq-dev/moq/pull/10074)) already enabled `kio`'s `model` dev-feature in `rs/moq-net/Cargo.toml` and added `src/lite/bounds_tests.rs`, so add this child's `kio::model` checks beside it.

Public API: none expected. Wire: none unless a counterexample requires a `lite-07` fix before freeze.
