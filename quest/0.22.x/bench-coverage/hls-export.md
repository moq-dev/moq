# [S] Benchmark moq-hls export, segment coalescing, transmux, and VOD packaging on swole

## Goal

`rs/moq-hls` has a deterministic `swole` benchmark
(`rs/moq-hls/benches/hls_export.rs`) measuring `Rendition::segment` in-flight
request coalescing, uncoalesced segment group-range fetch and fMP4 transmuxing,
playlist rendering, and `segments::Consumer` sequential VOD packaging, wired
into Nightly (`sh/gh/nightly.sh`).

Non-goals: optimizing `moq-hls` or changing HLS output format.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): deterministic `swole` target
in `0.22.x`, wired into Nightly.

Currently `rs/moq-hls` only benchmarks empty-catalog include lookups
(`rs/moq-hls/benches/include.rs`). `Rendition::segment` coalesces overlapping
requests for the same segment (`rs/moq-hls/src/export/rendition.rs`, `coalesce`
via `WeakShared`), while uncoalesced or staggered segment requests fetch every
group in the segment span (dozens to hundreds of short groups for 20-100 ms
audio) and mux fMP4 on demand.

Implement `rs/moq-hls/benches/hls_export.rs` (workspace-unique name, avoiding
`moq-mux`'s existing `export` bench) using `swole::bench`:

- **In-flight coalescing (`segment_coalesce`):** overlap concurrent requests
  (1, 16, 128) for the same in-flight segment against groups per segment (1
  video GOP of 60 frames, 20 audio groups at 100 ms, 100 audio groups at
  20 ms). Assert via instrumentation/counters that overlapping waiters share
  exactly one group-range fetch and one transmux (not N), and verify
  byte-identical fMP4 output.
- **Uncoalesced transmux (`segment_transmux`):** sweep staggered/distinct
  segment requests across the window (1, 8, 32 segments) x groups per segment
  (1 video GOP, 20 audio groups at 100 ms, 100 audio groups at 20 ms) to
  measure the group-fetch and fMP4 mux CPU and allocation cost directly.
- **Playlist rendering (`playlist`):** sweep sliding window length (8, 32,
  128 segments) x rendition count (1, 4, 8) for master and media playlists,
  verifying rendered playlist validity.
- **VOD consumer (`vod_segments`):** sweep rendition count (1, 4) x segments
  per run (16, 128) through `segments::Consumer`, verifying every segment
  sequence is produced in order with non-empty CMAF output.
- Register `[[bench]] name = "hls_export"` in `rs/moq-hls/Cargo.toml` and add
  `--bench hls_export` to `sh/gh/nightly.sh` (verify paired Nightly leg
  runtime stays well under 1 hour).

Public API: none. Wire: none.

## Related

- [Low-Latency HLS export](/quest/0.22.x/ll-hls/README.md) - extends `moq-hls` export with parts and delta updates
