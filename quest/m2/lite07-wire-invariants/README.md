# Prove lite-07 wire-affecting implicit invariants or fix counterexamples

## Goal

The four wire-affecting implicit invariant families in `rs/moq-net` for `moq-lite-07`, one child quest each (cache and proven-gap soundness; non-overlapping `[Group Start, End)` spans and nondecreasing reconstructed timestamps below `2^61`; per-range subscription, drop, and reset accounting; and peer-reachable wire bounds) are each either proved at code level with `kio::model` or Verus, or refuted with a concrete counterexample that is fixed (when small and non-breaking) or tracked in a reproducible fix quest before [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire.

Boundaries and non-goals: completion is defined by those four bounded families rather than an open-ended audit; covers only strict wire-affecting invariants whose counterexample could require a `lite-07` wire change before freeze; no new standalone TLA+ models; Rust proofs only (relying on `AGENTS.md` Cross-Package Sync and `just test interop --all` for any `lite-07` wire fix synced to `js/net` until `rust2` ships `@moq/net`); non-wire `moq-net` lifecycles, `kuic`, `kio`, `moq-uring`, `moq-tokio`, `moq-relay`, and `moq-auth` wait in [formal invariants](/quest/m4/formal-invariants/README.md).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- Goal: ✅ Core protocol, transport, and runtime layers first, expanding to the full repo if core uncovers useful issues (rejected: full repo immediately; audit/inventory only; drop).
- Timing: ✅ Split: strict `lite-07` wire-affecting invariants gate [lite-07 finalization](/quest/m2/lite07-finalize.md) in `m2`, while non-wire and transport/runtime invariants wait in `m4` after the `0.22.0` cut (rejected: all after `0.22.0`; all before `0.22.0`; all `moq-net` and `js/net` invariants in `m2`; wire plus `moq-auth` logic in `m2`).
- Tools: ✅ Code-level proofs only using `kio::model` and Verus in `m2` (already available in Nix/Nightly; Kani joins in `m4` after [codec-kani](/quest/m4/codec-kani.md)), with no new TLA+ models (rejected: new TLA+ models; one-shot proofs; dropping Kani or Verus).
- JS handling: ✅ Rust proofs only; skip formalizing hand-written `js/net` since [rs2ts-js](/quest/m5/rs2ts-js.md) will replace it, keeping normal Cross-Package Sync and interop tests for any wire fix (rejected: TS BFS checker; replaying generated conformance vectors on hand-written `js/net`).
- Counterexamples: ✅ Fix small non-breaking root causes inline and file reproducible fix quests (in `m2` if wire-breaking, `m3` if non-breaking) for larger counterexamples (rejected: fix every counterexample inline; file quests only).

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes): ✅ gate this quest (and therefore [lite07-finalize](/quest/m2/lite07-finalize.md)) on the three core `moq-net` correctness quests ([moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md), moq-net-proven-tail-and-idle (landed in [moq-dev/moq#9958](https://github.com/moq-dev/moq/pull/9958)), and `moq-net-logical-track-skips`) so formal verification checks the fixed state machine and catches any wire flaw before `lite-07` freezes (rejected: running them in parallel inside `m2`). Narrowed 2026-11-30 below to the cache and proven-gap soundness and per-range accounting children.

Decided 2026-11-30 (maintainer, `/quest-run`): ✅ split out the invariant families that don't touch the track accounting [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) rewrites, and prove them now; only the families that depend on it keep waiting (rejected: waiting for #9961 to land and starting the whole quest then).

#9961 rewrites `rs/moq-net/src/model/track.rs` (`Producer` accounting with crate-private `start_at`, new `Producer::drop_to`/`skip_to`, `append_group` no longer overwriting drops, `TrackState::drops`, `Holdings`, and `Cursor`) and `src/model/track/{fill,hole,miss}.rs`, plus `TrackRun` history starts (`src/lite/publisher.rs`) and `SubFillRun`'s forwarding of upstream drops (`src/lite/subscriber.rs`). So the cache and proven-gap soundness and the per-range accounting children each require it, while the group span and timestamp child (`time.rs`, `model/{time,group}.rs`, `lite/group.rs`, `track::Neighbors::admit`) and the wire bounds child (`coding/` and the `lite/` control codecs) touch none of that code and start now. [lite07-finalize](/quest/m2/lite07-finalize.md) requires this epic, so it still waits on every child.

Wire bounds settled in [moq-dev/moq#10074](https://github.com/moq-dev/moq/pull/10074), pending the Waiting decision below: a subscription's live ranges and their fold are model-checked with `kio::model` (`rs/moq-net/src/lite/bounds_tests.rs`); every decoder's length and count checks were audited site by site and measured at their worst case, with the nightly `lite`, `announce`, `path`, and `varint` fuzz targets as the second check; five per-message CPU counterexamples (SUBSCRIBE_UPDATE retunes and folds, ANNOUNCE_REQUEST parts, removals, and SYNCED) were fixed inline. Non-wire costs that scale with session state went to [lite07-update-cost](/quest/m3/lite07-update-cost.md) and [announce-state-cost](/quest/m3/announce-state-cost.md).

Guidance:
- Start from `debug_assert!`, comments stating assumptions, unchecked indexing/arithmetic, cross-module contracts, and wire-boundary invariants not already covered by `route-algebra` (Agda) or existing `rs/moq-net/verify/` specs.
- `kio`'s `model` feature is enabled in `rs/moq-net/Cargo.toml`'s `[dev-dependencies]`, so `kio::model` checks run in `cargo nextest` (`just check`); `src/model/spans_model.rs` shows the pattern of replaying an accepted call history through the real producers. Verus proofs on `rs/moq-net` use attribute syntax in its sources (see `src/model/time.rs`) and are checked by the verify-only `rs/moq-net/verify-verus/` package, which `rs/justfile`'s `verify` recipe (`nix develop .#verus --command just rs verify`) and Nightly's `kio-verify` job run; later children add their proofs to the sources it builds.
- If any counterexample requires a `lite-07` wire change, file an `m2` fix quest (requiring `lite07-finalize` to wait on it) with the minimal failing trace and keep `drafts/draft-lcurley-moq-lite.md` and `js/net` in sync when fixed.

Public API: none expected. Wire: none unless a counterexample requires a `lite-07` fix before freeze.

## Waiting

- Maintainer: The wire bounds child asked for every peer-reachable bound to be proved with `kio::model` or Verus. [moq-dev/moq#10074](https://github.com/moq-dev/moq/pull/10074) model-checked the stateful one (a subscription's live ranges and their fold). The stateless decoder bounds were instead checked site by site, measured at their worst case, and left to the nightly fuzz targets, and the child was deleted on that basis. Each decoder bound is a local length or count check before an allocation. Is that enough for lite-07 freeze?
  - Accept the audit and fuzz coverage, leaving decoder proofs to [codec-kani](/quest/m4/codec-kani.md) (Recommended) - `kio::model` explores state machines, not byte strings, and proving every decode site in Verus means annotating the `Decoder` slicing each goes through, which Kani checks on the code as written; the audit found no decoder counterexample
  - Restore the wire bounds child for Verus proofs of each decoder bound before freeze - stronger proofs, but holds this epic and lite-07 finalization on that annotation work

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m4/formal-invariants/README.md) - covers the remaining core pillars and retires Rust `.tla` specs after 0.22.0
- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - waits on this pass before freezing the lite-07 wire
