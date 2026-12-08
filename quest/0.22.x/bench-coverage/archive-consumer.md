# [S] Benchmark moq-archive Consumer replay, seek, and concurrent fanout on swole

## Goal

`rs/moq-archive` has a deterministic `swole` benchmark
(`rs/moq-archive/benches/consumer.rs`) measuring `moq_archive::Consumer` CPU,
allocations, and throughput across cold join, `Time`-anchor seek, sequential
VOD drain, and index refresh over objects-per-track x concurrent consumers,
wired into Nightly (`sh/gh/nightly.sh`).

Non-goals: benchmarking real S3/R2/MinIO network latency or duplicating the
store round-trip count test in `/quest/m4/archive-store-bench.md`.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): deterministic `swole` target
in `0.22.x`, wired into Nightly.

Currently `rs/moq-archive` only benchmarks `Producer::run`
(`rs/moq-archive/benches/producer.rs`). Reading large archives under many
concurrent VOD/DVR viewers stresses index lookup, track cursor state, and
object deserialization.

Implement `rs/moq-archive/benches/consumer.rs` on `swole::bench` backed by
`object_store::memory::InMemory` (populated outside timed calls):

- **Sequential VOD drain (`drain`):** sweep objects per track (64, 512, 4096)
  x concurrent consumers (1, 8, 32), verifying every consumer receives every
  group and frame payload in order.
- **Cold join & `Time`-anchor seek (`seek`):** sweep objects per track (64,
  512, 4096) x tracks per broadcast (1, 4) for resolving a mid-archive `Time`
  anchor and reading the first target group, verifying exact timestamp bounds.
- **Index refresh (`refresh`):** sweep tracks (1, 8) x newly appended objects
  (1, 64, 512) on an already-indexed archive to expose any O(N) full-index
  rescan per refresh.
- Register `[[bench]] name = "consumer"` in `rs/moq-archive/Cargo.toml` and
  add `--bench consumer` to `sh/gh/nightly.sh`.

Public API: none. Wire: none.

## Related

- [Archive reads count their store round trips](/quest/m4/archive-store-bench.md) - counts deterministic `LIST`/`GET` store round trips via `mock.rs`
