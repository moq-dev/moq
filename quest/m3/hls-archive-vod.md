# [M] Zero-payload archive and VOD HLS indexing in moq-hls

## Goal

`moq-hls` renders VOD (`#EXT-X-PLAYLIST-TYPE:VOD` + `#EXT-X-ENDLIST` on finished tracks) and `[start, end)` range playlists over archived broadcasts by lazily indexing only the requested rendition over a metadata-only subscription (backed by [moq-archive-meta-reads](/quest/0.22.x-later/moq-archive-meta-reads.md) and [hls-metadata-indexing](/quest/m3/hls-metadata-indexing.md)), replaying historical catalog snapshots for mid-recording codec changes, and computing VOD `EXT-X-TARGETDURATION` as `ceil(max(EXTINF))` instead of `2 * segment_length`.

Non-goals: `moq-net` metadata-serving APIs ([moq-net-meta-serving](/quest/0.22.x/moq-net-meta-serving.md)), `moq-archive` ranged header reads and v3 decoding ([moq-archive-meta-reads](/quest/0.22.x-later/moq-archive-meta-reads.md)), or flipping `moq-archive` writers to v3 skips ([moq-archive-v3-skip-writes](/quest/m4/moq-archive-v3-skip-writes.md)).

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit):
- ✅ Gate archive/VOD indexing in `moq-hls` on metadata-only subscriptions ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) backed by header-only archive reads so playlist rendering never downloads media payloads for catalog-described renditions (rejected: lazy per-rendition full-object scan; synthetic fixed-grid VOD playlist; deferring).
- ✅ Compute VOD `EXT-X-TARGETDURATION` from the scanned metadata as `ceil(max(EXTINF))` (keeping `2 * segment_length` only for live sliding playlists).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ narrow this quest strictly to `rs/moq-hls` VOD/`[start, end)` playlist rendering, historical catalog replay, and storage-traffic tests, requiring both [hls-metadata-indexing](/quest/m3/hls-metadata-indexing.md) and [moq-archive-meta-reads](/quest/0.22.x-later/moq-archive-meta-reads.md), fixing the stale `Container::Cts` note (`gridded()` rejects `Cts`), and updating `archive_tests.rs`'s zero-payload fixture from `VP8` (which keeps probing) to `avc1`/`hvc1` with `description`.

Scope (`rs/moq-hls`):
- **VOD and `[start, end)` playlist mode (`Broadcaster` / `Rendition` / `Server`):**
  - Emit `#EXT-X-PLAYLIST-TYPE:VOD` and `#EXT-X-ENDLIST` once a track is finished, with `EXT-X-TARGETDURATION = ceil(max(EXTINF))`.
  - Index archive renditions lazily per requested rendition over a metadata-only subscription through public `track::Range`: `Start::Oldest` for full VOD, or `Start::Time` at the segment-grid boundary at or before `start` with `end: Some(end)`. Keep scanning past `end` through already-recorded metadata until the grid can close the last requested segment (or recorded metadata runs out, never waiting on a live publisher), omitting any unproven trailing segment so range playlists stay finite and never disagree with full VOD, then trim to `[start, end)`. Test an off-grid group whose placement depends on a successor past the rounded boundary.
  - Reuse the container timing, marker-probing, and in-band resize probing rules from [hls-metadata-indexing](/quest/m3/hls-metadata-indexing.md) (`avc1`/`hvc1` with `description` skip probing; CMAF passthrough keeps a timing/payload probe path; `Container::Cts` remains rejected by `gridded()`).
- **Historical catalog replay (`rs/moq-hls/src/export/mod.rs`):**
  - Read the archived catalog snapshot in force at the range start, replay each later timed catalog update through the range (HLS reads latest-only today), and emit a new `EXT-X-MAP` + `EXT-X-DISCONTINUITY` on each configuration change.
- **Storage-traffic tests (`rs/moq-hls/src/export/archive_tests.rs`):**
  - Use a multi-rendition catalog-described `avc1`/`hvc1` fixture (note existing `archive_tests.rs:216` uses `VP8`, which keeps probing!) to record every GET range from a cold `Consumer::open`, counting catalog reads and ambiguous-marker probe reads separately from media-track reads:
    - `Consumer::open` and `master.m3u8` fetch zero media payload bytes (ranged frame-table header reads allowed);
    - `media.m3u8` performs only ranged frame-table reads for the requested rendition alone (zero ambiguous-marker probes on a clean recording);
    - a segment request downloads only payload bytes covering that segment's groups.
  - Test an archive recording a mid-stream codec change renders the right `EXT-X-MAP` per segment.

Public API: additive VOD and `[start, end)` range playlist API in `moq-hls`. Wire: none.

## Required

- [Index unwatched HLS renditions over metadata-only subscriptions](/quest/m3/hls-metadata-indexing.md) - establishes the metadata-only `WatchMedia`, probing, and marker rules reused here
- [moq-archive header-only reads and v3 decoding](/quest/0.22.x-later/moq-archive-meta-reads.md) - provides ranged frame-table reads and container-agnostic metadata serving in `moq-archive`

## Related

- [Enable moq-archive v3 skip writes](/quest/m4/moq-archive-v3-skip-writes.md) - adds the end-to-end v3 skip-write replay test once writers flip to v3
