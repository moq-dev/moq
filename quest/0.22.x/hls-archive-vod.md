# [M] VOD and range HLS playlists over an archive in moq-hls

## Goal

`moq-hls` renders VOD (`#EXT-X-PLAYLIST-TYPE:VOD` + `#EXT-X-ENDLIST` on
finished tracks) and `[start, end)` range playlists by lazily indexing only
the requested rendition over a metadata-only subscription (with targeted
payload probing only on video renditions that can resize without a catalog
update), computing `EXT-X-TARGETDURATION` as `ceil(max(EXTINF))` of the actual
playlist instead of `2 * segment_length`.

`moq-archive` already answers metadata-only subscriptions from ranged reads of
its per-object frame tables, and payload reads from ranged reads of the groups
asked for, so a playlist indexed over metadata downloads no media
([moq-dev/moq#13563](https://github.com/moq-dev/moq/pull/13563)).

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit):

- ✅ Gate archive/VOD indexing in `moq-hls` on metadata-only subscriptions
  ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) so playlist
  rendering never downloads media payloads for audio and fixed-geometry
  avc1/hvc1 renditions (rejected: lazy per-rendition full-object scan;
  synthetic fixed-grid VOD playlist without scanning groups).
- ✅ Compute VOD `EXT-X-TARGETDURATION` from the scanned metadata as
  `ceil(max(EXTINF))` (keeping `2 * segment_length` only for live sliding
  playlists where future GOP phase shifts are unknown).

Decided 2026-12-24 (maintainer, on
[moq-dev/moq#13563](https://github.com/moq-dev/moq/pull/13563#issuecomment-8031897280)):

- ✅ A range per rendition, such as `rendition.vod(start..end)` returning a
  playlist handle, with `media.m3u8?start=&end=` on `Server`. Live playlists
  stay as they are (rejected: a mode on the whole exporter's config).
- ✅ An object a finished recording can't read is listed as a gap, and the
  playlist still ends (rejected: failing the playlist request).

Finding that gap: once a track finished, `moq_net`'s `Ordered` and
`meta::Ordered` hand over every other group, report no `Item::Gap` for the
unreadable ones, and end in the store's error instead of `None`
([moq-dev/moq#13487](https://github.com/moq-dev/moq/pull/13487)). So the index
takes the span from its neighbours: from the end of the last group read before
it (`GROUP_END`, or its last frame) to the start of the next one read, with
nothing said of the keys between. `SUBSCRIBE_SKIP` or an `Item::Gap` covering
them says the hole was known instead; an ordinary gap between two groups is
reported as one. In a version 3 recording the span includes the hole below the
unreadable object, whose skips only that object records. The error alone comes
after every group, so list the gap and `#EXT-X-ENDLIST` then. Two cases the
code doesn't answer yet: a time start inside the unreadable object fails the
subscription before any group, and nothing names the next readable one to start
from; and an unreadable newest object, which `moq-archive` reads to start a
track's feed, ends that track's readers with an error and no groups. `an_unreadable_object_is_not_read_per_key` in
`rs/moq-archive/src/consumer/tests.rs` pins what a reader sees.

Scope:

1. **VOD and range playlist mode (`rs/moq-hls`):**
   - Render VOD/history and `[start, end)` range playlists on `Rendition` and
     `Server` (emitting `#EXT-X-PLAYLIST-TYPE:VOD` and
     `#EXT-X-ENDLIST` once a track is finished, and setting
     `EXT-X-TARGETDURATION` to `ceil(max(EXTINF))` from the scanned metadata).
   - Index archive renditions lazily per requested rendition, where every
     rendition is indexed as soon as the broadcast opens today, over a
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
     full VOD. Then trim the rendered playlist to `[start, end)`. Test an
     off-grid group whose placement depends on a successor past the rounded
     boundary.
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
2. **Storage-traffic tests (`rs/moq-hls/src/export/archive_tests.rs`):**
   extend `playlists_download_no_media_and_segments_only_their_own` so
   `media.m3u8` reads the frame tables of the requested rendition alone, plus
   the marker-probe reads of an ambiguous tiny frame, counted separately and
   zero on a recording without one. An archive recording a codec change partway
   through renders the right init per segment, and a skip that arrives after
   the last media object was written lists as a skip.

Public API: additive VOD/range playlist API in `moq-hls`. Stored format: none.
Wire: none.
