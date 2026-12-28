# [L] Prune and consolidate rs/moq-mux and test/ts suites

## Goal

Consolidate and prune `rs/moq-mux`'s remaining test lines (MoQ-layer TS integration tests plus `fmp4`, `consumer.rs`, `mkv`, `flv`, `catalog/producer.rs`, and `jitter.rs`) and `test/ts`'s ~12k lines by collapsing repetitive container/export/recovery scenarios into table-driven and model tests and deleting redundant historical per-bug unit tests, while keeping every container format (fMP4, MPEG-TS, MKV, FLV, MP4) and gateway behavior intact.

Non-goals: dropping MPEG-TS or any other container/gateway; changing `moq-mux` public API or muxing semantics; pruning the pure-TS unit tests that move to `kodecs-mpegts` (migrated to [moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` codebase pruning): ✅ keep all containers and gateways and prune MPEG-TS and `moq-mux` test bloat (rejected: dropping MPEG-TS, SRT, RTSP, MKV, or FLV/RTMP; keeping only fMP4).

Amended 2026-12-07 (maintainer, `/quest-plan` on `kodecs-mpegts`): ✅ pure-TS unit tests (`schedule`, `health`, `psi`, `mux_rate`, `step`, `video`, `video_timing`, and non-MoQ parser/muxer unit tests) move to `kodecs-mpegts` and consolidate there ([moq-dev/kodecs#220](https://github.com/moq-dev/kodecs/issues/220)); this quest runs after [kodecs-mpegts](/quest/0.22.x/kodecs-mpegts.md) lands to prune the remaining MoQ-TS integration tests, any unextracted non-TS container tests, and `test/ts/`.

Amended 2026-12-25 (maintainer, `/quest-plan` empirical test audit): ✅ `container/consumer.rs`, `jitter.rs`, `catalog/producer.rs`, and `ts/schedule.rs:3259` were consolidated earlier, in `0.22.0`; pure `fmp4`, `mkv`, `flv`, and `codec` tests follow `0.24/kodecs-{mp4,mkv,flv,parsers}` extractions rather than being pruned twice. Preserve the 30-day empirically proven `"good tests"`: `tests/ts/recovery.rs` (`long_faults_hold_their_latency`, `a_congested_path_sheds_what_it_made_late` - 6 fedora bug sessions, 23 fails), `container/ts/release_test.rs` (`a_backlog_stays_in_the_source_until_due`), `container/ts/health.rs` (`a_flagged_break_without_a_pcr_remeasures_the_rate`), and `container/mp4::tests::apple_lists_the_chapters`.

Baseline (2026-11-28, before `kodecs-mpegts` extraction):

- `rs/moq-mux/src/container/ts/` had 40,546 test lines (`export_test.rs` 13.3k, `import.rs` tests 11.7k, `export.rs` tests 4.5k, `schedule.rs` tests 3.7k, `revision_test.rs` 2.1k, `recovery_test.rs` 2.0k, `export_timing_test.rs` 1.7k, plus `pes_packet_test.rs`, `passthrough_test.rs`, `import_test.rs`, `release_test.rs`).
- `test/ts/` adds another 11,988 lines of TS tests/harness code.
- Other large `moq-mux` test pools: `container/fmp4` (10,546 test lines), `container/consumer.rs` (5,670), `container/mkv` (5,250), `container/flv` (3,956), `catalog/producer.rs` (2,522), `jitter.rs` (2,091).

Approach (keep all `klaw`/TS-BFS formal models, fuzzers, property/model tests, and interop tests intact; use mocked time where applicable; delete narrow historical per-bug unit tests whose observable invariant is already proved):

1. Deduplicate fixture construction and repetitive MoQ-TS integration/export/timing/recovery permutations remaining in `container/ts/` and `test/ts/` into parameterized tables and shared model checks, keeping the long-recovery model and distinct edge cases.
2. Apply the same consolidation pass only to remaining MoQ-layer non-TS integration tests that will not move in `0.24/kodecs-{mp4,mkv,flv,parsers}` (leaving pure `fmp4`/`mkv`/`flv` unit tests to move with those extractions rather than pruning them twice, and leaving already-consolidated `consumer.rs`, `jitter.rs`, and `catalog/producer.rs` alone).
3. Benchmark and report before/after compile time, `cargo nextest run -p moq-mux` runtime, test LOC, and `moq-mux` production line coverage in `## Validation`.

Public API: none. Wire: none.

## Required

- [Adopt kodecs-mpegts in moq-mux](/quest/0.22.x/kodecs-mpegts.md) - moves pure-TS unit tests out of `moq-mux` first
