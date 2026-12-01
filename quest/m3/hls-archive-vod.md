# [M] Zero-payload archive and VOD HLS indexing in moq-hls

## Goal

`moq-archive` stays container-agnostic and answers metadata-only subscriptions
via ranged reads of its existing per-object frame tables without downloading
media payload bytes from object storage; and `moq-hls` renders VOD
(`#EXT-X-PLAYLIST-TYPE:VOD` + `#EXT-X-ENDLIST` on finished tracks) and
`[start, end)` range playlists by lazily indexing only the requested rendition
over a metadata-only subscription (with targeted payload probing only on
inline-parameter-set video renditions that can resize without a catalog
update), computing `EXT-X-TARGETDURATION` as `ceil(max(EXTINF))` of the actual
playlist instead of `2 * segment_length`.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit):

- ✅ Gate archive/VOD indexing in `moq-hls` on metadata-only subscriptions
  ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) backed by header-only
  archive reads so playlist rendering never downloads media payloads for
  catalog-described renditions (rejected: lazy per-rendition full-object scan
  before metadata-only; synthetic fixed-grid VOD playlist without scanning
  groups; deferring archive/VOD planning).
- ✅ Compute VOD `EXT-X-TARGETDURATION` from the scanned metadata as
  `ceil(max(EXTINF))` (keeping `2 * segment_length` only for live sliding
  playlists where future GOP phase shifts are unknown).

Scope:

1. **Public moq-net metadata serving (prerequisite):** separate metadata
   serving (`broadcast::Producer::serve_meta`, `rs/moq-net/src/model/broadcast.rs`)
   and header-only frame writes (`group::Producer::write_header`,
   `rs/moq-net/src/model/group.rs`) are crate-private, so an archive answering
   through the public request API falls back to its payload copy, and writing
   empty payload frames would advertise size zero. Make a public opt-in on the
   broadcast request handler that serves a separate metadata copy, plus a
   public header-only group write that keeps each frame's declared size, and
   mirror both in `js/net`. Also let `track::Ordered` report the publisher's
   declared skips (such as an `Item::Skip` range): today it yields only groups
   and gaps, so the recorder cannot see a skip (found re-reviewing
   [moq-dev/moq#9690](https://github.com/moq-dev/moq/pull/9690) and
   [moq-dev/moq#9699](https://github.com/moq-dev/moq/pull/9699)).
2. **Container-agnostic metadata serving in `moq-archive` (`rs/moq-archive`):**
   - Keep `moq-archive` container-agnostic (depending only on `moq-net`, never
     `moq-mux` or `hang`).
   - Keep version 2 frame tables readable: this quest ships in a patch after
     the `0.22.0` cut, and a reader accepts exactly `VERSION`
     (`rs/moq-archive/src/lib.rs`), so changing what existing bytes mean would
     refuse every 0.22 recording. Persist each group's explicit `GROUP_END`
     extent and the declared skip ranges (`SUBSCRIBE_DROP(SKIP)`) in an
     additive member or companion record a reader can skip, beside the group
     starts, frame timestamps, and frame lengths it already writes.
   - Because archive objects are write-once (`rs/moq-archive/src/producer/track.rs`),
     when a `GROUP_END` extent or declared skip arrives after the flush timer
     has already written a group's last media frame (such as before a pause
     with no subsequent frames), write a small write-once metadata-only archive
     record carrying that extent/skip so replay always finds the pause
     boundary even if no more frames arrive. Replay re-declares skips with
     `Producer::skip_groups`.
   - Answer metadata-only subscriptions via ranged reads of those frame-table
     headers and metadata-only records, emitting the persisted frame headers,
     `GROUP_END` extents, and declared skips without downloading media payload
     bytes from object storage.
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
     `SUBSCRIBE_DROP(SKIP)`, plus tiny-size candidate marker probing when
     ambiguous, matching `hls-metadata-indexing.md` and accounting for LOC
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
     (`rs/moq-hls/src/export/mod.rs`). Retain targeted keyframe probing in
     `moq-hls` only for renditions that can resize in band, as
     `hls-metadata-indexing.md` decides by codec and sample entry. Media
     payload bytes for catalog-described renditions are fetched only when an
     HTTP client requests a segment, except for the ambiguous-marker probe
     above, whose reads are counted apart.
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

Public API: additive VOD/range playlist API in `moq-hls`; additive `moq-net`
and `js/net` metadata serving (a metadata-copy opt-in and a header-only group
write) and a declared-skip item from `track::Ordered`. Wire: none beyond
metadata subscriptions.
