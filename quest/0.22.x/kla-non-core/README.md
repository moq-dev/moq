# Prove non-core media, JSON, and gateway invariants with kla

## Goal

Exhaustively check the stateful non-core Rust crates (`moq-hls`, `moq-transcode`, `moq-mux`, `moq-audio`, `moq-video`, `moq-json`, and `moq-webrtc`) with `kla` in `cargo nextest` (`Machine` + `kla::live` for graphs and fair liveness immediately on `kla 0.4.0`, and `kla::history` for unmodified real-object replay once published and adopted in [moq-dev/moq#11390](https://github.com/moq-dev/moq/issues/11390)), fixing small non-breaking root causes inline and filing reproducible fix quests for larger counterexamples.

Non-goals: `moq-e2ee` (scheduled for deletion in [delete-e2ee](/quest/0.23/delete-e2ee.md)), DASH MPD export in `moq-hls` (scheduled for deletion in [delete-hls-dash](/quest/0.23/delete-hls-dash.md)), pure MPEG-TS engine parsing and T-STD scheduling moved to `kodecs-mpegts` ([moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)), numeric or parser arithmetic better suited to Kani or fuzzing, weak-memory atomics (Miri GenMC / Verus), or adding standalone `.tla` specs.

## Plan

Conventions for every child quest:

- Add `kla = { workspace = true }` as a `[dev-dependencies]` entry in each target crate so production builds carry no `kla` dependency.
- Keep every `kla` check deterministic and fast enough for `cargo nextest` in `just ci`, with witness reachability (`find`) or negative-control mutants proving each rule has teeth.
- Fix small non-breaking root causes inline; file reproducible fix quests for larger or breaking counterexamples.

Epic's own closing work (once all children merge):

1. Verify every `kla` suite added by this epic runs cleanly under `just ci` without inflating nextest runtime budgets.
2. Update `REVIEW.md` -> Models to document the non-core `kla` coverage alongside the core protocol models.

Public API: none. Wire: none.

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m3/formal-invariants/README.md) - core protocol, transport, runtime, and relay `kla` proofs
- [Prove moq-archive crash and object-store fault consistency with kla](/quest/0.22.x/archive-crash-kla.md) - sibling non-core `kla` proof for `moq-archive`
- [Prove post-exporter moq-ffi cancellation and demand-release invariants with kla and Kani](/quest/0.24/ffi-lifecycle-proofs.md) - sibling post-exporter FFI `kla` proof
