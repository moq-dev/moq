# [L] Prove lite-07 wire-affecting implicit invariants or fix counterexamples

## Goal

The four wire-affecting implicit invariant families in `rs/moq-net` for `moq-lite-07` listed below (cache and proven-gap soundness; non-overlapping `[Group Start, End)` spans and nondecreasing reconstructed timestamps below `2^61`; per-range subscription, drop, and reset accounting; and peer-reachable wire bounds) are each either proved at code level with `kio::model` or Verus, or refuted with a concrete counterexample that is fixed (when small and non-breaking) or tracked in a reproducible fix quest before [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire.

Boundaries and non-goals: completion is defined by those four bounded families rather than an open-ended audit; covers only strict wire-affecting invariants whose counterexample could require a `lite-07` wire change before freeze; no new standalone TLA+ models; Rust proofs only (relying on `AGENTS.md` Cross-Package Sync and `just test interop --all` for any `lite-07` wire fix synced to `js/net` until `rust2` ships `@moq/net`); non-wire `moq-net` lifecycles, `moq-quic`, `kio`, `moq-uring`, `moq-tokio`, `moq-relay`, and `moq-auth` wait in [formal invariants](/quest/m4/formal-invariants/README.md).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- Goal: ✅ Core protocol, transport, and runtime layers first, expanding to the full repo if core uncovers useful issues (rejected: full repo immediately; audit/inventory only; drop).
- Timing: ✅ Split: strict `lite-07` wire-affecting invariants gate [lite-07 finalization](/quest/m2/lite07-finalize.md) in `m2`, while non-wire and transport/runtime invariants wait in `m4` after the `0.22.0` cut (rejected: all after `0.22.0`; all before `0.22.0`; all `moq-net` and `js/net` invariants in `m2`; wire plus `moq-auth` logic in `m2`).
- Tools: ✅ Code-level proofs only using `kio::model` and Verus in `m2` (already available in Nix/Nightly; Kani joins in `m4` after [codec-kani](/quest/m4/codec-kani.md)), with no new TLA+ models (rejected: new TLA+ models; one-shot proofs; dropping Kani or Verus).
- JS handling: ✅ Rust proofs only; skip formalizing hand-written `js/net` since [rs2ts-js](/quest/m5/rs2ts-js.md) will replace it, keeping normal Cross-Package Sync and interop tests for any wire fix (rejected: TS BFS checker; replaying generated conformance vectors on hand-written `js/net`).
- Counterexamples: ✅ Fix small non-breaking root causes inline and file reproducible fix quests (in `m2` if wire-breaking, `m3` if non-breaking) for larger counterexamples (rejected: fix every counterexample inline; file quests only).

Decided 2026-11-29 (maintainer, `/quest-plan` on `moq-net` root causes): ✅ gate this quest (and therefore [lite07-finalize](/quest/m2/lite07-finalize.md)) on the three core `moq-net` correctness quests ([moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md), [moq-net-proven-tail-and-idle](/quest/m2/moq-net-proven-tail-and-idle.md), and [moq-net-logical-track-skips](/quest/m2/moq-net-logical-track-skips.md)) so formal verification checks the fixed state machine and catches any wire flaw before `lite-07` freezes (rejected: running them in parallel inside `m2`).

Scope of wire-affecting implicit invariants to extract and check in `rs/moq-net`:
1. **Cache and proven-gap soundness** (`src/ledger.rs`, `src/model/track/{hole,miss,fill,held}.rs`, `src/model/cache.rs`): what a subscription delivers never depends on what a copy happens to hold, and proven gap ledgers never forge missing-group proof or suppress valid fills.
2. **Non-overlapping group spans and timestamp monotonicity** (`src/time.rs`, `src/model/group.rs`, `src/lite/group.rs`): `[Group Start, End)` spans never overlap, frame timestamp deltas are unsigned, reconstructed timestamps are nondecreasing and below `2^61` (valid variable-cadence deltas such as `100, 140, 150` with deltas `40, 10` are accepted), and scale conversions never overflow or reorder groups.
3. **Per-range subscription, drop, and reset contracts** (`src/model/subscription/{cover,window}.rs`, `src/lite/{publisher,subscriber}.rs`, `src/tail.rs`): `Priority`, `Group Order`, `Max Age`, `SUBSCRIBE_DROP`/`SKIP`, `GROUP_END`, and `RESET_STREAM_AT` accounting stay consistent across updates, age expiry, and plain resets without dropping owed groups or stranding credit.
4. **Peer-reachable wire bounds and framing** (`src/lite/{setup,auth,announce,tracks,subscribe,group,identity}.rs`, `src/coding/`): every peer-supplied length, count, path, identity, and control/route update is bounded by design so no peer can force unbounded memory or state per message.

Guidance:
- Start from `debug_assert!`, comments stating assumptions, unchecked indexing/arithmetic, cross-module contracts, and wire-boundary invariants not already covered by `route-algebra` (Agda) or existing `rs/moq-net/verify/` specs.
- Enable `kio`'s `model` feature in `rs/moq-net/Cargo.toml`'s `[dev-dependencies]` so fast `kio::model` checks run in `cargo nextest` (`just check`). Where this quest adds Verus proofs on `rs/moq-net`, add a verify-only `rs/moq-net/verify-verus/` (or workspace verify) package matching `rs/kio/verify/`'s attribute-syntax layout so plain builds compile no Verus crate, and extend `rs/justfile`'s `verify` recipe (`nix develop .#verus --command just rs verify`) so Nightly's `kio-verify` job checks it.
- If any counterexample requires a `lite-07` wire change, file an `m2` fix quest (requiring `lite07-finalize` to wait on it) with the minimal failing trace and keep `drafts/draft-lcurley-moq-lite.md` and `js/net` in sync when fixed.

Public API: none expected. Wire: none unless a counterexample requires a `lite-07` fix before freeze.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - fixes `handlers == 0` auto-`NotFound` and local/relay cache parity before invariant checking
- [Enforce proven lite-07 accounting, unified non-07 wait timer, and sound idle and live-join completion](/quest/m2/moq-net-proven-tail-and-idle.md) - fixes proven `arrivals`, `joins_answered`, and idle teardown before invariant checking
- [Retain identity-scoped skips on the logical track across route switches](/quest/m2/moq-net-logical-track-skips.md) - fixes bounded logical-track skip retention before invariant checking

## Related

- [Prove core implicit invariants and retire Rust TLA+ models](/quest/m4/formal-invariants/README.md) - covers the remaining core pillars and retires Rust `.tla` specs after 0.22.0
- [Finalize moq-lite-07](/quest/m2/lite07-finalize.md) - waits on this pass before freezing the lite-07 wire
