# [S] Prove lite-07 group spans and timestamps or fix counterexamples

## Goal

In `rs/moq-net`, `moq-lite-07` `[Group Start, End)` spans never overlap, frame timestamp deltas are unsigned, reconstructed timestamps are nondecreasing and below `2^61` (valid variable-cadence deltas such as `100, 140, 150` with deltas `40, 10` are accepted), and scale conversions never overflow or reorder groups. Each invariant is proved at code level with `kio::model` or Verus, or refuted with a concrete counterexample that is fixed (when small and non-breaking) or tracked in a reproducible fix quest before [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire.

Non-goals: the other three wire-invariant families (sibling quests in this epic); varint Kani proofs, which stay in [codec-kani](/quest/m4/codec-kani.md).

## Plan

Unblocked per the epic's 2026-11-30 split: [moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961) changes none of this family's code. It rewrites the `track::Producer` entry points (`append_group`, `create_group`, new `drop_to`/`skip_to`), but every new group still passes `track::Neighbors::admit` and `group::Producer::finish_at`'s end check, and skips and drops create no spans. Prove the invariant at those shared checks rather than at the `Producer` methods, so #9961 landing changes nothing proved here.

Scope: `src/time.rs`, `src/model/time.rs` (`Timestamp`, `Timescale`, `MAX_TIMESTAMP`, scale conversion), `src/model/group.rs` (frame timestamps and `finish_at` ends), `src/lite/group.rs` (encoding and decoding deltas and `Group Start`), and `Neighbors::admit` in `src/model/track.rs`. Follow the epic's [shared decisions and guidance](/quest/m2/lite07-wire-invariants/README.md) (tools, counterexample handling, `kio::model`/Verus setup).

Checks to state and prove:
- Scale conversion and delta reconstruction are total and monotone on their accepted domain (Verus fits this arithmetic), and every encoded timestamp fits a QUIC varint after zigzag.
- A decoder fed any peer bytes either rejects them or yields nondecreasing timestamps below `2^61` and a group end no earlier than its last frame.
- `Neighbors::admit` plus `finish_at` never admit a group whose start lies inside another held group's span, including at the eviction watermark (`Origin::Unverified`).

Public API: none expected. Wire: none unless a counterexample requires a `lite-07` fix before freeze.
