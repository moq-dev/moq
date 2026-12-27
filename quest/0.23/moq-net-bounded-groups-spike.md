# [M] Spike: bounded groups and group-boundary failover in moq-net

## Goal

A measured verdict on how much LoC, state-machine complexity, lock contention, and bug surface `moq-net` sheds under two separable simplifications, prototyped in a throwaway draft PR that never merges:

1. **Bounded groups + payload-layer compression**: enforce a hard 32 MiB max group size (rejecting larger groups at write/receive), deleting mid-group frame shedding, warm-start `Head` lending (`lend`/`borrows`/`settle_loan` in `track/state.rs`), mid-group `Flight` boarding (`track/flight.rs`), fastest-reader `Pace`, `group/prefetch.rs`, and in-transport `flate2` compression (`model/flate.rs`, `group/content.rs`, `ietf/flate.rs`; not `lite/compress.rs`, which is lite-07's announce path codec).
2. **Group-boundary failover**: replace frame-exact mid-group route failover and multi-copy draining (`rs/moq-net/src/model/resume/` ~23k LoC and `js/net/src/resume.ts` ~6.3k prod / 12.7k test LoC) with clean group-boundary failover on route switch (at most one in-flight GOP lost on switch, recovered at the next keyframe) while preserving seamless live + VOD time-addressed subscriptions, `Identity` + `Epoch` restart detection, and default IETF `moq-transport` interop.

Deliver exact before/after LoC (prod + test across Rust and JS), compiled `.text` (`moq-relay` / `moq-ffi`, baseline `7,782 KiB` / `7.6 MiB` for `moq_net` + `kixel_net` per [audit-cost](/quest/0.24/audit-cost.md)) and `@moq/net` raw/gzip/Brotli bundle size (`sh/size/bundles.ts`), struct field/state counts, relay `chat`/`fanout` instruction & lock-wait profiles, cache-oracle multi-seed sweep behavior, observable live failover glitch duration (1 s and 2 s GOPs), and a concrete consumer-contract impact analysis (`moq-archive`, `moq-hls`, `moq-json`, `moq-stats`, `hang`, `moq.pro`) with an independent keep/drop recommendation for each slice (`Drop`, `Slice 1 only`, `Slice 2 only`, or `Slice 1+2`).

Non-goals: merging the prototype directly; dropping seamless live/VOD range or time-addressed subscriptions; dropping IETF `moq-transport` from default `@moq/net`; breaking `moq-lite-07` wire compatibility; or removing `moq-archive` DVR or `track::Requests` fill handlers needed by archive/HLS VOD without measuring their impact separately.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan` codebase pruning): ✅ run a time-boxed throwaway spike measuring LoC and complexity reduction of bounded groups and group-boundary failover before committing to a `moq-net` model rewrite (rejected: immediate bounded-group cut in `0.23`; full rewrite without spike; keeping as-is without measuring).

Amended 2026-12-27 (maintainer, `/quest-plan` roadmap refocus): ✅ promote this spike from `0.24` into `0.23` (keeping seamless live/VOD and default IETF `moq-transport` in `@moq/net`), fold JS `resume.ts` / `@moq/net` bundle-size and failover-glitch measurements into Slice 2, and make this spike's Slice 2 verdict feed [spmc-fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) so the two spikes never build conflicting prototypes: if Slice 2 returns Keep, `spmc-fanout` simplifies to single-writer `TrackLog` without mid-group `(split_key, split_frame)` stitching; if Slice 2 returns Drop, `spmc-fanout` keeps writer-side `contiguous_frontier()` mid-group failover.

Baseline on `main` (2026-12-24):

- `rs/moq-net/src/model/` is **173,848 LoC** (64,322 prod + 109,526 test): `model/track/` is 67,687 LoC (`state.rs` 5,667 prod, `miss.rs` 3,882 prod with 39 fields, `flight.rs` 494 prod), `model/resume/` + `resume_model.rs` is 21,141 LoC (`reader.rs` 2,965 prod with 28 fields), and `model/group.rs` + `model/group/` is 13,194 LoC (`group.rs` 7,623 prod).
- In-transport `Compression::Deflate` is used only by JSON/catalog/stats producers (`hang/src/catalog/root.rs`, `moq-json`, `moq-stats`, `moq-mux/src/json.rs`, `moq-mux/src/report.rs`).

What to prototype and measure:

1. **Slice 1 (Bounded groups + no transport DEFLATE)**: cap groups at `MAX_CACHE_BYTES` (32 MiB), strip shedding, `WARM`/`FLOOR`, `Head` lending, `Flight`, `Pace`, `Prefetch`, and `flate2` dual-storage from `model/group*` and `model/track*`. Record exact deleted prod/test LoC and check which callers/tests actually construct >32 MiB groups or rely on transport DEFLATE. `moq-lite-07` negotiates DEFLATE per track (`Compression = 0x1` in `TRACK_INFO`), so the prototype drops it only to measure: report separately the code that serving and relaying DEFLATE tracks for lite-07 peers needs, which adoption keeps while lite-07 is supported.
2. **Slice 2 (Group-boundary failover)**: on top of Slice 1 (or independently if Slice 1 is dropped), replace `rs/moq-net/src/model/resume/` and `js/net/src/resume.ts`'s multi-copy split/backfill/draining state machine with simple group-boundary route switching while keeping seamless live + VOD time-addressed subscriptions and default IETF `moq-transport` interop intact. Record incremental prod/test LoC removed, `@moq/net` raw/gzip/Brotli bundle delta, compiled `.text` delta, cache-oracle multi-seed sweep impact, and failover glitch duration on 1 s / 2 s GOPs plus JSON/archive continuity (`moq-json` windows and `moq-archive`).
3. **Measure performance**: run `just bench-fanout` and `just bench-profile "instructions lock"` (`chat` and `fanout`) comparing `main`, Slice 1, standalone Slice 2 (when evaluated independently of Slice 1), and Slice 1+2 to see whether removing `Pace`/loan/resume indirection also improves hot-path CPU or lock contention.
4. **Publish verdict**: summarize findings and trade-offs in the draft PR body with an independent keep/drop verdict for each slice (`Drop`, `Adopt Slice 1 only`, `Adopt Slice 2 only`, or `Adopt Slice 1+2`) so [spmc-fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) knows unambiguously whether group-boundary failover won; if recommending adoption, file follow-up GitHub issue(s) for `/quest-plan` and close the throwaway draft PR without merging.

Public API: none (throwaway spike). Wire: none.

## Related

- [Spike: writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - consumes this spike's Slice 2 verdict (single-writer group-boundary `TrackLog` if Slice 2 wins, else writer-side `contiguous_frontier()` mid-group failover)
- [Spike: split append-only StreamSlab vs frame/segment.rs and packed small-frame blocks](/quest/0.24/perf/stream-slab-spike.md) - sibling `moq-net` data-plane spike
- [Prune the rest of rs/moq-net's tests that other checks already prove](/quest/0.22.0/prune-tests-moq-net.md) - complementary `moq-net` test reduction
