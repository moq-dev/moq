# [L] Prune and consolidate rs/moq-mux and MPEG-TS tests

## Goal

Consolidate and prune redundant `rs/moq-mux` (~95k test lines at baseline) and `test/ts` (~12k lines) tests (especially the ~52.5k lines of MPEG-TS tests) by collapsing repetitive container/export/recovery scenarios into table-driven and model tests and deleting redundant historical per-bug unit tests, while keeping every container format (fMP4, MPEG-TS, MKV, FLV, MP4) and gateway behavior intact.

Non-goals: dropping MPEG-TS or any other container/gateway; changing `moq-mux` public API or muxing semantics.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning): ✅ keep all containers and gateways and prune MPEG-TS and `moq-mux` test bloat (rejected: dropping MPEG-TS, SRT, RTSP, MKV, or FLV/RTMP; keeping only fMP4).

Baseline (2026-11-28):

- `rs/moq-mux/src/container/ts/` has 40,546 test lines (`export_test.rs` 13.3k, `import.rs` tests 11.7k, `export.rs` tests 4.5k, `schedule.rs` tests 3.7k, `revision_test.rs` 2.1k, `recovery_test.rs` 2.0k, `export_timing_test.rs` 1.7k, plus `pes_packet_test.rs`, `passthrough_test.rs`, `import_test.rs`, `release_test.rs`).
- `test/ts/` adds another 11,988 lines of TS tests/harness code.
- Other large `moq-mux` test pools: `container/fmp4` (10,546 test lines), `container/consumer.rs` (5,670), `container/mkv` (5,250), `container/flv` (3,956), `catalog/producer.rs` (2,522), `jitter.rs` (2,091).

Approach (following the [epic](/quest/m4/prune-tests/README.md) guardrails):

1. Deduplicate fixture construction and repetitive export/import/timing/recovery permutations in `container/ts/` and `test/ts/` into parameterized tables and shared model checks, keeping the long-recovery model and distinct edge cases.
2. Apply the same consolidation pass to `fmp4`, `consumer.rs`, `mkv`, `flv`, `catalog/producer.rs`, and `jitter.rs`, deleting narrow per-bug tests whose invariant is already proved by model/property tests.
3. Benchmark and report before/after compile time, `cargo nextest run -p moq-mux` runtime, test LOC, and `moq-mux` coverage in `## Validation`.

Public API: none. Wire: none.
