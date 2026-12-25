# [M] Consolidate MoQ-owned moq-mux tests (consumer, jitter, catalog) and ts/schedule Cartesian loop

## Goal

Cut ~8k LoC and ~30 slot-seconds from `rs/moq-mux` immediately in `0.22.0` across the MoQ-owned modules that stay in `moq-mux` regardless of upstream `moq-dev/kodecs` container extractions (`container/consumer.rs`, `jitter.rs`, `catalog/producer.rs`), plus trim `container/ts/schedule.rs:3259`'s 8.84 s Cartesian test loop.

Non-goals: touching `container/fmp4`, `container/mp4`, `container/mkv`, `container/flv`, or `codec/` (tracked for upstream extraction in [kodecs-mp4](/quest/0.24/kodecs-mp4.md), [kodecs-mkv](/quest/0.24/kodecs-mkv.md), [kodecs-flv](/quest/0.24/kodecs-flv.md), and [kodecs-parsers](/quest/0.24/kodecs-parsers.md)), touching the rest of `container/ts/` or `test/ts/` (owned by [prune-tests-moq-mux-ts](/quest/0.24/prune-tests-moq-mux-ts.md) behind [kodecs-mpegts](/quest/0.24/kodecs-mpegts.md)), or weakening `container/ts/recovery_test.rs`, `container/ts/release_test.rs`, `container/ts/health.rs`, or `container/mp4::tests::apple_lists_the_chapters`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ prune MoQ-owned `moq-mux` test suites now (`container/consumer.rs`, `jitter.rs`, `catalog/producer.rs`, and `ts/schedule.rs:3259`) while leaving pure container/codec tests (`fmp4`, `mp4`, `mkv`, `flv`, `codec`) for `0.24` `kodecs-*` extractions so those files are not touched twice (rejected: pruning all non-TS `moq-mux` now including `fmp4`/`mkv`/`flv`/`codec`; deferring all of `moq-mux` until `0.24`).

Measured local baseline (`azure-arm`, `quest gate sh/rs/select.sh test --all`):

- `rs/moq-mux/src/jitter.rs:2946-6537`: **3,592 LoC**, 115 unit tests, **23.65 slot-s**
- `rs/moq-mux/src/container/consumer.rs:2337-7526`: **5,190 LoC**, 142 unit tests
- `rs/moq-mux/src/catalog/producer.rs:2210-5109`: **2,900 LoC**, 76 unit tests (lines `579-2208` are shipped production code; `:567` is only a `#[cfg(test)] impl Clone`)
- `rs/moq-mux/src/container/ts/schedule.rs:3259` (`repeats_cost_no_deadline`): **8.84 s** single test (#11 slowest Rust test in the workspace)

Approach:

1. **`rs/moq-mux/src/jitter.rs:2946-6537`** (-2.5k LoC, -18 slot-s):
   - Replace the 115 repetitive single-scenario jitter/burst/clock-skew unit tests with a concise parameterized property suite driving synthetic arrival traces (steady, bursty, reordered, clock-drift, silence gap) and asserting delay bounds, monotonicity, and bounded state, while preserving the `#[cfg(test)]` sibling modules declared at `:2930-2945` (`turnaround`, `backlog`, `leads`, `opened`) and every `klaw` / invariant helper under `src/jitter/`.
2. **`rs/moq-mux/src/container/consumer.rs:2337-7526`** (-3.8k LoC):
   - Consolidate single-case group/frame ordering, skip, discontinuity, and end-of-track unit piles into one table-driven + randomized consumer property test against a reference frame sequence, while preserving `#[cfg(test)] mod model;` at `:2334`.
3. **`rs/moq-mux/src/catalog/producer.rs:2210-5109`** (-1.8k LoC):
   - Collapse per-field catalog diff/rendition update unit tests inside `mod test` (`2210-5109`, never touching shipped production code at `579-2208`) into one declarative table + round-trip property test covering hang/MSF catalog invariants and limits.
4. **`rs/moq-mux/src/container/ts/schedule.rs:3259`** (`repeats_cost_no_deadline`, 8.84 s -> <1.5 s):
   - Replace the exhaustive `5 media x 5 cadences x 5 changes x delays x 2 grid` Cartesian product in debug unit runs with boundary corners + a deterministic seeded sample (preserving the `grid` vs non-`grid` deadline-cost invariant).
5. **Validation**: run `just ci` via `quest gate`, reporting before/after `moq-mux` test LoC, test count, slot-seconds, `moq-mux lib (test)` compile time, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Prune and consolidate rs/moq-mux and test/ts suites](/quest/0.24/prune-tests-moq-mux-ts.md) - remaining TS pruning gated on `kodecs-mpegts`
- [Shard black-box tests out of moq-net and moq-mux lib (test)](/quest/0.22.0/dev-velocity/shard-net-mux-tests.md) - complementary `moq-mux` compile-time speedup
- [Adopt kodecs-mpegts in moq-mux](/quest/0.24/kodecs-mpegts.md) - upstream TS extraction
- [Spike: adopt kodecs-mp4 in moq-mux](/quest/0.24/kodecs-mp4.md) - upstream MP4/fMP4 extraction
- [Spike: adopt kodecs-mkv in moq-mux](/quest/0.24/kodecs-mkv.md) - upstream MKV extraction
- [Spike: adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - upstream FLV extraction
- [Spike: adopt kodecs-parsers in moq-mux](/quest/0.24/kodecs-parsers.md) - upstream codec parser extraction
