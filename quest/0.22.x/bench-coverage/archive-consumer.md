# [S] Benchmark moq-archive Consumer replay, seek, and concurrent fanout on swole

## Goal

`rs/moq-archive` has a deterministic `swole` benchmark
(`rs/moq-archive/benches/archive_consumer.rs`) measuring `moq_archive::Consumer`
in-process CPU, allocations, and throughput across cold join, `Time`-anchor
seek, sequential VOD drain, and incremental index refresh (varying existing
indexed history with a fixed append batch before scheduled full
reconciliation), wired into Nightly (`sh/gh/nightly.sh`).

Non-goals: benchmarking real S3/R2/MinIO network latency or replacing the
store round-trip count test in `/quest/m4/archive-store-bench.md`.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): deterministic `swole` target
in `0.22.x`, wired into Nightly.

Currently `rs/moq-archive` only benchmarks `Producer::run`
(`rs/moq-archive/benches/producer.rs`). `/quest/m4/archive-store-bench.md`
guards object-store `LIST`/`GET` round-trip counts (which `InMemory` cannot
gate because in-memory round trips cost microseconds). Even with minimal
round trips, serving large VOD/DVR archives to many concurrent viewers pays
in-process CPU and heap allocation cost in index binary search, per-track
cursor state, and group/frame deserialization; this `InMemory` `swole` bench
measures that local compute and allocation cost alongside the round-trip count
test.

Implement `rs/moq-archive/benches/archive_consumer.rs` (workspace-unique name)
on `swole::bench` backed by `object_store::memory::InMemory` (populated
outside timed calls):

- **Sequential VOD drain (`drain`):** sweep objects per track (64, 512, 4096)
  x concurrent consumers (1, 8, 32), verifying every consumer receives every
  group and frame payload in order.
- **Cold join & `Time`-anchor seek (`seek`):** sweep objects per track (64,
  512, 4096) x tracks per broadcast (1, 4) for resolving a mid-archive `Time`
  anchor and reading the first target group, verifying exact timestamp bounds.
- **Incremental index refresh (`refresh`):** hold the newly appended batch
  fixed (1 new object per track) and sweep existing indexed object count per
  track (64, 512, 4096) x tracks (1, 8), measuring a refresh occurring before
  the consumer's scheduled full reconciliation. Back this row with a small
  bench-local `ObjectStore` fixture (rather than `object_store::memory::InMemory`,
  whose `list_with_delimiter` and `list_with_offset` linearly scan existing
  keys) that returns track prefixes directly and seeks to the requested object
  offset (`BTreeMap::range`), so only an accidental O(N) consumer rescan of
  existing indexed history shows up as a slope across history size.
- Register `[[bench]] name = "archive_consumer"` in `rs/moq-archive/Cargo.toml`
  and add `--bench archive_consumer` to `sh/gh/nightly.sh`.

Public API: none. Wire: none.

## Related

- [Archive reads count their store round trips](/quest/m4/archive-store-bench.md) - guards deterministic `LIST`/`GET` store round-trip counts via `mock.rs`
