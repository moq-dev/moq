# [M] Spike: bounded groups and group-boundary failover in moq-net

## Goal

A measured verdict on how much LoC, state-machine complexity, lock contention, and bug surface `moq-net` sheds under two separable simplifications, prototyped in a throwaway draft PR that never merges:

1. **Bounded groups + payload-layer compression**: enforce a hard 32 MiB max group size (rejecting larger groups at write/receive), deleting mid-group frame shedding, warm-start `Head` lending (`lend`/`borrows`/`settle_loan` in `track/state.rs`), mid-group `Flight` boarding (`track/flight.rs`), fastest-reader `Pace`, `group/prefetch.rs`, and in-transport `flate2` compression (`model/flate.rs`, `group/content.rs`, `lite/compress.rs`, `ietf/flate.rs`).
2. **Group-boundary failover**: replace frame-exact mid-group route failover and multi-copy draining (`model/resume/`) with clean group-boundary failover on route switch (at most one in-flight GOP lost on switch, recovered at the next keyframe).

Deliver exact before/after LoC (prod + test), struct field/state counts, relay `chat`/`fanout` instruction & lock-wait profiles, and a concrete consumer-contract impact analysis (`moq-archive`, `moq-hls`, `moq-json`, `moq-stats`, `hang`, `moq.pro`) with a keep / partial (1 only) / drop recommendation.

Non-goals: merging the prototype directly; changing `moq-net`'s shipped wire protocol or public API in this PR; removing `moq-archive` DVR or `track::Requests` fill handlers needed by archive/HLS VOD without measuring their impact separately.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` codebase pruning): ✅ run a time-boxed throwaway spike measuring LoC and complexity reduction of bounded groups and group-boundary failover before committing to a `moq-net` model rewrite (rejected: immediate bounded-group cut in `0.23`; full rewrite without spike; keeping as-is without measuring).

Baseline on `main` (2026-12-24):

- `rs/moq-net/src/model/` is **173,848 LoC** (64,322 prod + 109,526 test): `model/track/` is 67,687 LoC (`state.rs` 5,667 prod, `miss.rs` 3,882 prod with 39 fields, `flight.rs` 494 prod), `model/resume/` + `resume_model.rs` is 21,141 LoC (`reader.rs` 2,965 prod with 28 fields), and `model/group.rs` + `model/group/` is 13,194 LoC (`group.rs` 7,623 prod).
- In-transport `Compression::Deflate` is used only by JSON/catalog/stats producers (`hang/src/catalog/root.rs`, `moq-json`, `moq-stats`, `moq-mux/src/json.rs`, `moq-mux/src/report.rs`).

What to prototype and measure:

1. **Slice 1 (Bounded groups + no transport DEFLATE)**: cap groups at `MAX_CACHE_BYTES` (32 MiB), strip shedding, `WARM`/`FLOOR`, `Head` lending, `Flight`, `Pace`, `Prefetch`, and `flate2` dual-storage from `model/group*` and `model/track*`. Record exact deleted prod/test LoC and check which callers/tests actually construct >32 MiB groups or rely on transport DEFLATE.
2. **Slice 2 (Group-boundary failover)**: on top of Slice 1, replace `model/resume/`'s multi-copy split/backfill/draining state machine with simple group-boundary route switching. Record incremental prod/test LoC removed, plus failover gap impact on media and JSON/chat tracks (especially `moq-json` windows and `moq-archive` recording continuity).
3. **Measure performance**: run `just bench-fanout` and `just bench-profile "instructions lock"` (`chat` and `fanout`) comparing `main`, Slice 1, and Slice 1+2 to see whether removing `Pace`/loan/resume indirection also improves hot-path CPU or lock contention.
4. **Publish verdict**: summarize findings and trade-offs in the draft PR body with a clear recommendation (Drop, Adopt Slice 1 only, or Adopt Slice 1+2); if recommending adoption, file follow-up GitHub issue(s) for `/quest-plan` and close the throwaway draft PR without merging.

Public API: none (throwaway spike). Wire: none.

## Related

- [Spike: split append-only StreamSlab vs frame/segment.rs and packed small-frame blocks](/quest/0.24/perf/stream-slab-spike.md) - sibling `moq-net` data-plane spike
- [Prune the rest of rs/moq-net's tests that other checks already prove](/quest/0.24/prune-tests/moq-net.md) - complementary `moq-net` test reduction
