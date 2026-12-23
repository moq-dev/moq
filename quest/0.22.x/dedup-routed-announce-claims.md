# [M] Deduplicate routed announce claims and benchmark announce-listing memory

## Goal

Add a `swole` retained-bytes benchmark swept over viewers and broadcasts to verify announce-listing memory, and store each announce claim once in `rs/moq-net/src/lite/publisher/routed.rs` instead of duplicating and double-indexing it across `told` and `live`.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import` of [moq-dev/moq#12929](https://github.com/moq-dev/moq/issues/12929)):
- ✅ Add a retained-bytes benchmark swept over viewers and broadcasts and deduplicate announce claims in `rs/moq-net/src/lite/publisher/routed.rs` (rejected: adding the benchmark only; closing).

Verified evidence:
- Relay memory per viewer per announced broadcast rose from 1.7 KB (pre-0.22.0) to 3.2 KB (1.34 GB vs 0.72 GB at 400 viewers × 1,000 broadcasts). A heap profile attributes ~39% to the per-peer route table and most of the rest to the session's own copy in `rs/moq-net/src/lite/publisher/routed.rs`.
- In `Answer` (`rs/moq-net/src/lite/publisher/routed.rs:277-279`), `told: Claims<(Source, Claim)>` (`:277`, what the node last told) and `live: Claims<(Announced, Claim)>` (`:279`, what the peer was last sent, with `above` clamped to `depth` and compared in `Answer::sync` at `:1267` to emit `Wire::Change`) duplicate every `(Path, Identity)` key and claim payload in two maps, and `Claims<V>` (`:58`) double-indexes every key in both `map: HashMap<Named, V>` and `paths: BTreeMap<Path, BTreeSet<Identity>>`.
- Neither idle-conn-memory nor [bench-retained-counters](/quest/0.24/bench-retained-counters.md) covers announce-listing memory.
- Open PR [moq-dev/moq#12854](https://github.com/moq-dev/moq/pull/12854) (lite07-recheck-exact-claims) also touches `told` claims in `routed.rs`; coordinate cleanly if it lands first.

Guidance:
1. **Benchmark first**: add a `swole` `retained_bytes` benchmark swept independently over both `viewers` and `broadcasts` (`items = viewers * broadcasts`, per the `AGENTS.md` fan-out sweep rule) in `rs/moq-net/benches/` (e.g. `claims.rs` or `announce.rs`), measuring steady-state heap retained by viewers listing announced broadcasts. Record before-and-after retained bytes per `(viewer, broadcast)` in the PR body and update `bench/README.md` if a new target is added.
2. **Deduplicate entries in `routed.rs`**: merge `told` and `live` in `Answer` into one per-claim map entry (eliminating duplicate `(Path, Identity)` keys and `Claims`'s redundant parallel `HashMap<Named, V>` + `BTreeMap<Path, BTreeSet<Identity>>` indexing) while preserving `within` / `reached` prefix lookup semantics and O(log N) scaling on existing `rs/moq-net/benches/claims.rs` cases (`claims`, `revoke`, `narrow`, `regions`). Because `told` (what the node last told) and `live` (what the peer was last sent, with `above` clamped to `depth`) can differ during re-announces and grant-change `stale` deferrals, the merged entry must preserve the last-sent claim (or a compact form of it, such as storing it only when it differs from `told` plus the clamped `above`) so `Answer::sync` (`:1229`) still detects every change and emits `Wire::Change`.
3. Inspect sharing of immutable claim/path data with the per-peer route table (~39% of the profile) and share where straightforward without widening into a full origin rewrite; if significant per-peer route-table overhead remains after `routed.rs` deduplication, measure it and file a focused follow-up issue.
4. Verify with the new retained-bytes benchmark, `cargo bench --locked -p moq-net --features _fuzz --bench claims`, `just test rs`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#12929](https://github.com/moq-dev/moq/issues/12929)

## Related

- [Restore the remaining retained-heap benches on swole](/quest/0.24/bench-retained-counters.md) - tracks other `swole` `retained_bytes` benchmarks
