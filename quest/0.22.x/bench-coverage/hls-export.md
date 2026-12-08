# [S] Benchmark moq-hls export, segment fanout, and VOD packaging on swole

## Goal

`rs/moq-hls` has a deterministic `swole` benchmark (`rs/moq-hls/benches/export.rs`)
measuring `export` playlist rendering, `Rendition::segment` group-range fetch
and fMP4 transmuxing under concurrent viewer fanout, and `segments::Consumer`
sequential VOD packaging, wired into Nightly (`sh/gh/nightly.sh`).

Non-goals: optimizing `moq-hls`, adding segment caching, or changing HLS
output format.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): deterministic `swole` target
in `0.22.x`, wired into Nightly.

Currently `rs/moq-hls` only benchmarks empty-catalog include lookups
(`rs/moq-hls/benches/include.rs`). Because `moq-hls`'s broadcaster pool shares
catalog/timeline/init state but not segment transmuxing, every HTTP viewer
fetches every group in a segment span (dozens to hundreds of short groups for
20-100 ms audio) and re-muxes fMP4 independently.

Implement `rs/moq-hls/benches/export.rs` using `swole::bench`:

- **Segment fanout (`segment_fanout`):** sweep concurrent segment readers
  (1, 16, 128) against groups per segment (1 video GOP of 60 frames, 20 audio
  groups at 100 ms, 100 audio groups at 20 ms) through `Rendition::segment`
  backed by an in-memory `moq-net` broadcast cache. Verify byte-identical fMP4
  output across viewers.
- **Playlist rendering (`playlist`):** sweep sliding window length (8, 32,
  128 segments) against rendition count (1, 4, 8) for master and media
  playlists, verifying rendered playlist validity.
- **VOD consumer (`vod_segments`):** sweep rendition count (1, 4) against
  segments per run (16, 128) through `segments::Consumer`, verifying every
  segment sequence is produced in order with non-empty CMAF output.
- Register `[[bench]] name = "export"` in `rs/moq-hls/Cargo.toml` and add
  `--bench export` to `sh/gh/nightly.sh` (verify paired Nightly leg runtime
  stays well under 1 hour).

Public API: none. Wire: none.

## Related

- [Low-Latency HLS export](/quest/0.22.x/ll-hls/README.md) - extends `moq-hls` export with parts and delta updates
