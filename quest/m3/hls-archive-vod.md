# [M] Zero-payload archive and VOD HLS indexing in moq-hls

## Goal

`moq-archive` stays container-agnostic and answers metadata-only subscriptions
via ranged reads of its existing per-object frame tables without downloading
media payload bytes from object storage; and `moq-hls` renders VOD
(`#EXT-X-PLAYLIST-TYPE:VOD` + `#EXT-X-ENDLIST` on finished tracks) and
`[start, end)` range playlists by lazily indexing only the requested rendition
over a metadata-only subscription (with targeted payload probing only on
video renditions that can resize without a catalog update), computing `EXT-X-TARGETDURATION` as `ceil(max(EXTINF))` of the actual
playlist instead of `2 * segment_length`.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit):

- ✅ Gate archive/VOD indexing in `moq-hls` on metadata-only subscriptions
  ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) backed by header-only
  archive reads so playlist rendering never downloads media payloads for
  audio and fixed-geometry avc1/hvc1 renditions (rejected: lazy per-rendition full-object scan
  before metadata-only; synthetic fixed-grid VOD playlist without scanning
  groups; deferring archive/VOD planning).
- ✅ Compute VOD `EXT-X-TARGETDURATION` from the scanned metadata as
  `ceil(max(EXTINF))` (keeping `2 * segment_length` only for live sliding
  playlists where future GOP phase shifts are unknown).

Scope:

1. **Public moq-net metadata serving (prerequisite):** separate metadata
   serving (`broadcast::Producer::serve_meta` / `serve_timestamps`,
   `rs/moq-net/src/model/broadcast.rs`) and header-only writes
   (`track::Producer::append_header`, `group::Producer::write_header`,
   `rs/moq-net/src/model/group.rs`, plus their `js/net` mirrors `serveMeta`,
   `serveTimestamps`, `appendHeader`, `writeHeader`) are now public on `main`,
   along with `broadcast::Requests::lister()` (`rs/moq-net/src/model/listing.rs`).
   Because [created-track-share-payload-timing.md](/quest/0.22.0/created-track-share-payload-timing.md)
   scopes `serve_meta()` to tracks served through `Requests`, `moq-archive`
   serves its archived tracks through `broadcast::Producer::requests()` paired
   with `Requests::lister()` (rather than eager `create_track`), keeping every
   stored track listed in `broadcast.tracks()` while receiving separate
   metadata requests. The declared-skip read on `track::Ordered` shipped in
   [moq-dev/moq#11362](https://github.com/moq-dev/moq/pull/11362).
2. **Container-agnostic metadata serving in `moq-archive` (`rs/moq-archive`):**
   - Keep `moq-archive` container-agnostic (depending only on `moq-net`, never
     `moq-mux` or `hang`).
   - Declared skip ranges (`SUBSCRIBE_SKIP`), the object version 3 format, and
     its rollout shipped in [moq-dev/moq#11362](https://github.com/moq-dev/moq/pull/11362).
   - Replace eager `create_track` in `rs/moq-archive/src/consumer/mod.rs` with
     `broadcast::Producer::serve_meta()`, `broadcast::Producer::requests()`, and
     `Requests::lister()` so stored tracks stay listed via `Lister` (`add`,
     `finish`, `remove`, `synced`) while payload and metadata subscriptions
     arrive as separate `track::Request`s on demand.
   - Answer metadata-only subscriptions (`request.meta() == true`) via ranged
     reads of the per-object frame-table headers and skip records, emitting the
     persisted frame headers, `GROUP_END` extents, and declared skips without
     downloading media payload bytes from object storage.
   - `Consumer::open` and later refreshes read only frame-table headers:
     today `refresh` GETs the newest object and the objects holding its group
     for every track (`rs/moq-archive/src/consumer/mod.rs`), so an unwatched
     rendition still downloads media. Payload fills issue ranged GETs for the
     requested groups rather than whole objects (`consumer/track.rs`).
3. **`moq-hls` VOD and range playlist mode (`rs/moq-hls`):**
   - Restore VOD/history and `[start, end)` range playlist rendering on
     `Broadcaster` / `Rendition` / `Server` (emitting `#EXT-X-PLAYLIST-TYPE:VOD`
     and `#EXT-X-ENDLIST` once a track is finished, and setting
     `EXT-X-TARGETDURATION` to `ceil(max(EXTINF))` from the scanned metadata).
   - Index archive renditions lazily per requested rendition over a
     metadata-only subscription through the public `track::Range`:
     `Start::Oldest` for full VOD, or `Start::Time` at the segment-grid
     boundary at or before `start` with `end: Some(end)`, so the scan stops on
     a growing archive and reads the first segment whole (`Start::Time` begins
     at the group holding the time, and the grid drops a segment that is not
     whole). Keep scanning past the request's end through the metadata already
     recorded, until the grid can close the last requested segment (a
     successor group or frame timing places every off-grid group, as
     `Grid::group` needs) or the recorded metadata runs out, never waiting
     on the publisher. A last segment whose membership is still unproven is
     left out of the range playlist, as the live grid leaves out a segment
     that is not whole, so the response is finite and never disagrees with
     full VOD. Then trim the rendered playlist to `[start, end)`. Test an off-grid group whose
     placement depends on a successor past the rounded boundary.
   - Pauses and group extents come from wire `GROUP_END` and
     `SUBSCRIBE_SKIP`, plus tiny-size candidate marker probing when
     ambiguous, matching live HLS indexing and accounting for LOC
     variable-length headers. A probe over moq-net fetches the whole group
     (`fetch_group` has no end; `group::Consumer::with_range` moves only the
     local cursor), so a probe may read small real frames when sizes collide,
     and the traffic tests count probe reads apart from segment reads.
   - Wire timestamps stand in for sample timing only where one frame is one
     sample (legacy, raw, LOC). A cts track's wire time is DTS, and a CMAF
     passthrough frame holds several samples stamped by its earliest PTS, so
     those renditions keep a payload or timing probe path.
   - Codec changes come from the archived catalog: read the snapshot in force
     at the range start, replay each later timed update through the range,
     and emit a new `EXT-X-MAP` plus `EXT-X-DISCONTINUITY` at each
     configuration change. HLS reads the catalog latest-only today
     (`rs/moq-hls/src/export/mod.rs`). The live index reads payloads for avc3,
     hev1, Annex-B, VP8, VP9 and AV1 to detect in-band resizes before
     listing a segment. For archives, probe each such keyframe in the
     requested range and count those reads and ambiguous-marker probes
     apart from requested segments.
4. **Storage-traffic tests (`rs/moq-hls/src/export/archive_tests.rs`):**
   - Tighten `archive_tests.rs` on multi-rendition catalog-described recordings
     to record every GET range from a cold `Consumer::open`, counting catalog
     reads apart from media-track reads, and assert that open and
     `master.m3u8` fetch no media payload bytes (header-only ranged reads of a
     frame table are allowed), `media.m3u8` performs only
     ranged frame-table reads for the requested rendition alone, plus the
     marker-probe reads of an ambiguous tiny frame, counted separately and
     zero on a recording without one, and a segment
     request downloads only payload bytes covering that segment's groups.
   - An archive recording a codec change partway through renders the right
     init per segment, and a skip that arrives after the last media object was
     written replays as a skip.

Public API: additive VOD/range playlist API in `moq-hls`. Stored format: none
beyond [moq-dev/moq#11362](https://github.com/moq-dev/moq/pull/11362). Wire:
none beyond metadata subscriptions.

## Related

- [Share payload timing for created tracks when serving metadata separately](/quest/0.22.0/created-track-share-payload-timing.md) - scopes `serve_meta` / `serve_timestamps` to on-demand tracks so created tracks share their payload copy
