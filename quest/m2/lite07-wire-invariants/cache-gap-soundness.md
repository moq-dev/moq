# [M] Prove lite-07 cache and proven-gap soundness or fix counterexamples

## Goal

In `rs/moq-net`, what a `moq-lite-07` subscription delivers never depends on what a copy happens to hold in cache, and proven gap ledgers never forge missing-group proof or suppress a valid fill. Each invariant is proved at code level with `kio::model` or Verus, or refuted with a concrete counterexample that is fixed (when small and non-breaking) or tracked in a reproducible fix quest before [lite-07 finalization](/quest/m2/lite07-finalize.md) freezes the wire.

Non-goals: the other three wire-invariant families (sibling quests in this epic); non-wire lifecycles, which wait in [formal invariants](/quest/m4/formal-invariants/README.md).

## Plan

Waits on [moq-net-publisher-accounting](/quest/m2/moq-net-publisher-accounting.md) ([moq-dev/moq#9961](https://github.com/moq-dev/moq/pull/9961)) per the epic's 2026-11-30 split and on group-skip-and-drop (decided 2026-11-30): `#9961` rewrites the cache-parity code (`Holdings::containing()`, `TrackState::reached_end()`, `TrackState::owed()`, `Cursor::passes()`, and `src/model/track/{hole,miss,fill}.rs`), and `group-skip-and-drop` removes per-group error tombstones and splits `lite-07-wip` `SUBSCRIBE_DROP` into `SUBSCRIBE_DROP`, `SUBSCRIBE_SKIP`, and `SUBSCRIBE_OLD`, so proving after both avoids proving code about to change.

Scope: `src/ledger.rs`, `src/model/skips.rs`, `src/model/track/{hole,miss,fill,held}.rs`, `src/model/cache.rs`, and the cache-facing parts of `src/model/track.rs`. Follow the epic's [shared decisions and guidance](/quest/m2/lite07-wire-invariants/README.md) (tools, counterexample handling, `kio::model`/Verus setup).

Checks to state and prove:
- Answering from cache only what upstream would answer: direct, cold-relay, and warmed-relay readers see identical groups and gaps for any eviction order (extend #9961's differential tests into a `kio::model` exploration over small producer/eviction/reader interleavings).
- A proven gap is only recorded from an answer that proves it, at the scope it proves (whole group vs frame slice), and never blocks a later valid fill. On `lite-07` the proofs are `GROUP_END` (no other start inside the finished span) and `SUBSCRIBE_DROP`/`SUBSCRIBE_SKIP`/`SUBSCRIBE_OLD` (declared skips and drops outside it); the `GROUP` header no longer carries `Previous Start`.
- Owed skip proofs under pool pressure (folded 2026-12-02 from [moq-dev/moq#10276](https://github.com/moq-dev/moq/issues/10276) item 3, maintainer `/quest-import`): keep `Skips` (`rs/moq-net/src/model/skips.rs:9-13`) evictable within the shared pool memory budget (never exempting every owed run from eviction, which would let a slow history reader grow records past the pool cap across route switches), and prove that when a skip proof for a still-owed range is shed under pool pressure, the reader treats that range as unknown, asks upstream, and waits for upstream's answer instead of turning the shed skip into `NOT_FOUND`.

Public API: none expected. Wire: none unless a counterexample requires a `lite-07` fix before freeze.

## Required

- [Make unaccounted producer groups impossible and unify local and relay cache parity](/quest/m2/moq-net-publisher-accounting.md) - rewrites the track accounting and cache parity this family proves
- [Fix largest() after skip, JS refusal errors, and one-shot OLD Max Age](/quest/m2/skip-largest-and-old-max-age.md) - fixes one-shot fill `SUBSCRIBE_OLD` `Max Age` preservation before proving cache soundness
