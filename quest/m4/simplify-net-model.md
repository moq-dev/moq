# [L] Audit and simplify niche features in moq-net's model

## Goal

Audit `rs/moq-net/src/model` (61.4k prod lines) and its `js/net` mirror after `0.22.0` to identify niche or over-engineered internal abstractions and features, land non-breaking internal simplifications directly (keeping behavior, wire, and public API intact), and surface any breaking model/wire simplification candidates for `/quest-plan` in the next breaking cycle.

Non-goals: dropping `moq-uring`, `kuic-sock`, or `qmux` (which stay and shrink via [qmux-consolidation](/quest/m4/qmux-consolidation/README.md)); making unapproved breaking API or wire changes inside this quest.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning):

- Transport and model complexity: ✅ keep `moq-uring` and `qmux` (letting `qmux-consolidation` shrink them) and audit `rs/moq-net/src/model` (and JS mirror) for niche features to simplify after `0.22.0` (rejected: dropping `moq-uring`/`kuic-sock`; dropping `qmux`; leaving `model` unaudited).

Baseline (2026-11-28): `rs/moq-net/src/model` holds 61,427 production lines (plus 63,999 test lines = 125.4k total), concentrated in:

- `model/track.rs` (16,051 prod lines) + `model/track/miss.rs` (2,321) + `model/track/fill.rs` (1,855)
- `model/origin.rs` (8,925 prod lines)
- `model/group.rs` (6,178 prod lines)
- `model/resume.rs` (4,870 prod lines) + `model/front.rs` (1,006)
- `model/broadcast.rs` (1,537), `model/bandwidth.rs` (1,325), `model/follow.rs` (865), `model/listing.rs` (759)

Approach:

1. Profile/map `rs/moq-net/src/model` by feature slice (multi-range subscription algebra, drop-reason ledger and fill/miss state machines, resume/copy capping/backfill, origin routing/listing, datagram tracks, bandwidth/stats) and measure each slice's prod LOC, coupling, and active callers across `moq` and downstream repos.
2. Land clear non-breaking internal simplifications (dead branches, over-split state machines, redundant adapters between `track.rs`, `miss.rs`, `fill.rs`, `resume.rs`, and `origin.rs`, mirrored in `js/net` where applicable). Verify them with the applicable models in `verify/` or their Rust replacements, session benches, and `just test interop --all`.
3. For any niche feature whose removal requires a public API or wire break (e.g., simplifying multi-range `SUBSCRIBE` constraints, drop-reason accounting, or unused track options), record the measured LOC savings and trade-offs and run `/quest-plan` as follow-up(s) rather than breaking API silently.

Public API: none in this quest (breaking candidates become follow-up quests). Wire: none.

## Related

- [Replace per-group error codes with permanent skip and retryable abort](/quest/m2/group-skip-and-drop/README.md) - pre-0.22 removal of per-group error tombstones and drop-reason error codes
- [Consolidate QMux and kuic state machines and verify them](/quest/m4/qmux-consolidation/README.md) - complementary transport simplification
- [Shared group serving and ingest](/quest/m4/shared-serve.md) - complementary `lite`/`ietf` wire-layer deduplication
- [Prune and consolidate rs/moq-net unit and integration tests](/quest/m4/prune-tests/moq-net.md) - complementary test-side reduction
- [Consolidate resume and track state](/quest/m3/resume-track-consolidation.md) - owns the `TrackState` and `resume` architecture changes this audit may encounter
- [Make implicit invariants explicit](/quest/m4/formal-invariants/README.md) - owns replacing the existing TLA+ checks with code-level proofs
