# [M] Fix HLS VOD zero-length gap downgrades and staggered rendition starts

## Goal

Multi-rendition VOD playlists rendered by `moq-hls` play smoothly in `hls.js` without ABR quality downgrades at GOP-covered slots and without stalling when renditions start at different times:

- Finished VOD playlists (`#EXT-X-PLAYLIST-TYPE:VOD` + `#EXT-X-ENDLIST`) credit healthy long GOPs across covered slots without fake `#EXT-X-GAP` rows, omit covered slots while keeping segment URIs on the declared segment grid, and count `EXT-X-MEDIA-SEQUENCE` from `0`.
- Incomplete/growing range playlists (which reload without `#EXT-X-ENDLIST` and can lose old segments to archive retention) keep a non-regressing `EXT-X-MEDIA-SEQUENCE` across reloads instead of hardcoding `0`.
- Staggered VOD rendition starts (a rendition added mid-recording, an included broadcast starting later than the root, or a rendition whose oldest archive object is unreadable) are padded back to a master-wide shared start derived from the earliest available media across the root and included variants, bounded by the VOD playlist segment limit (`MAX_SEGMENTS`), and verified together with the gap fix in `hls.js` so leading padding does not trigger persistent `EXT-X-GAP` quality downgrades or stalls.
- Live playback with GOPs longer than the segment grid is measured in `hls.js` before deciding whether live playlists need a separate media-sequence counter or a segment grid at least one GOP long.
- No public API breaks and no wire or stored format changes.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13638](https://github.com/moq-dev/moq/issues/13638) and [moq-dev/moq#13639](https://github.com/moq-dev/moq/issues/13639)):

- ✅ In finished VOD playlists (`Rendition::vod`), omit covered rows instead of only trailing ones, counting `EXT-X-MEDIA-SEQUENCE` from `0` while keeping segment URIs on their declared grid numbers (rejected: keeping `#EXT-X-GAP` / `#EXTINF:0.00000` rows in VOD; dropping rows blindly in live or reloading playlists, which breaks stateless cross-edge sequence agreement and shifts sequence numbers under retention).
- ✅ For live playlists with GOPs longer than the segment grid, measure `hls.js` live playback first before picking between a separate media-sequence count and a segment grid at least one GOP long (rejected: changing live playlist numbering before reproducing the downgrade live).
- ✅ Pad staggered VOD rendition starts back to a shared start bounded by `MAX_SEGMENTS`, designed and tested together with `#13638` in `hls.js` so leading padding neither stalls alignment nor triggers the `EXT-X-GAP` quality downgrade (rejected: leaving late-starting or damaged-start VOD renditions unaligned; unbounded leading gap padding).

### Background and code pointers

- On `main`, `row()` (`rs/moq-hls/src/export/rendition.rs:4880`, split into `row()` and `timed_row()` in [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609)) extends a GOP across a grid boundary only when `GROUP_END` declares its end and the extended duration fits `target_duration` (`rs/moq-hls/src/export/rendition.rs:4923-4928`). Covered slots within `target_duration` get `duration == 0` and `stop = true`; healthy GOPs longer than `2 * segment_length` (such as a 5 s GOP on a 2 s grid) or without `GROUP_END` (such as `a_successor_alone_does_not_prove_a_long_gop` in `rs/moq-hls/src/export/tests/long_gop.rs:70`) get non-zero gap rows over healthy media.
- `playlist_rows()` (`rs/moq-hls/src/export/rendition.rs:1904`) and PR `#13609`'s VOD `Render::poll` (`rs/moq-hls/src/export/rendition/vod.rs`) strip only trailing `row.stop && row.duration.is_zero()` entries. Interior covered slots remain, get `gap: s.stop` (`rs/moq-hls/src/export/rendition.rs:2029`), use the grid number for `media_sequence` (`rs/moq-hls/src/export/rendition.rs:1932`), and render `#EXT-X-GAP` (`rs/moq-hls/src/export/playlist.rs:245`) with `#EXTINF:0.00000,`.
- In Chromium with `hls.js` 1.7.5 on a healthy 18 s recording with 3 s GOPs on a 2 s grid, `hls.js` treats those `#EXT-X-GAP` entries as missing media (`fragGap`), switches down from 640x360 at 9 s, and penalizes the rendition for the rest of playback.
- Separately, RFC 8216 section 6.2.4 requires variants in a VOD master to start within one target duration of each other. In PR `#13609`, each rendition's `Rendition::vod` playlist begins at its first listable whole segment; `hls.js` 1.7.5 ignores `EXT-X-PROGRAM-DATE-TIME` for VOD alignment and places a shorter playlist at `t = 0`, causing `bufferAppendNoProgress`, ~6 s jumps, and stalls in 3 of 6 runs when one rendition's oldest archive object is unreadable.

### 1. Omit covered rows and extend healthy long GOPs in finished VOD playlists (`rs/moq-hls/src/export/rendition/vod.rs`)

- Distinguish genuine media loss/pauses (`hole`, `Size::Lost`, `break_continuity`, explicit pause markers or `SUBSCRIBE_SKIP`) from grid slots covered by a long GOP instead of inferring covered slots from `row.duration.is_zero()` alone.
- In VOD scans (`vod.rs`), remove the live `2 * segment_length` ceiling when calling `timed_row` (since finished VOD sets `EXT-X-TARGETDURATION` to `ceil(max(EXTINF))` from the actual playlist), and extend a segment across subsequent grid slots up to the next group's start whenever intervening keys are not missing (even when `GROUP_END` is absent), so healthy 5 s GOPs (past `2 * segment_length`) and 3.5 s GOPs without `GROUP_END` emit no spurious `#EXT-X-GAP` rows while genuine unreadable-object spans and explicit pauses still render `#EXT-X-GAP`. Keep live's conservative `a_successor_alone_does_not_prove_a_long_gop` behavior unchanged.
- For finished VOD playlists (`listing.complete == true`, emitting `#EXT-X-PLAYLIST-TYPE:VOD` and `#EXT-X-ENDLIST`, whose start can never move):
  - Omit all covered rows before assigning init-map start indices (`starts` in `Render::poll`) and rendering `Listing::render`, keeping genuine loss/pause `#EXT-X-GAP` rows.
  - Set `Snapshot::media_sequence` to `0` while keeping each `Segment::segment` URI (`seg/{generation}{tag}.{segment}.m4s`) on its declared grid number so any server resolves segment requests statelessly via `Want::Slots`.
- For incomplete/growing range playlists (`listing.complete == false`, no `#EXT-X-ENDLIST`, which players reload and where archive `--retention` can delete the oldest objects between reloads):
  - Do not hardcode `EXT-X-MEDIA-SEQUENCE:0` or drop covered rows in a way that shifts remaining segments' sequence numbers backward when retention prunes the front. Keep grid-based `EXT-X-MEDIA-SEQUENCE` (consistent with live playlists and Step 3 below) so reloads stay RFC 8216 section 6.2.1 compliant under retention.
- Keep `Want::Slots` / `Rendition::recorded` lookup keyed on grid slot numbers and keep `MAX_SEGMENTS` enforcement bounded across the scan so skipping covered rows cannot let an adversarial range loop without bound.

### 2. Align staggered VOD rendition starts from the root master (`rs/moq-hls/src/export/rendition/vod.rs`, `rs/moq-hls/src/export/mod.rs`, `rs/moq-hls/src/export/include.rs`, `rs/moq-hls/src/server/routes.rs`)

- Compute the shared start at the root master across all root and included variants together, rather than from a per-broadcast catalog timestamp alone:
  - Archive retention always protects the catalog track's newest object (`protected()` in `rs/moq-archive/src/consumer/index.rs:159`), so a single initial catalog stays stamped at `t = 0` even after 24 h of `--retention 1h`; padding from the catalog timestamp would emit tens of thousands of leading gaps and eventually fail with `RangeTooLong`.
  - An initial catalog stamped with `clock.now()` (`rs/moq-mux/src/catalog/producer.rs:625`) can also be stamped one slot after the first media keyframe, leaving a healthy variant a slot earlier than a damaged sibling if padded only to the catalog stamp.
  - Included broadcasts watch their own catalogs (`rs/moq-hls/src/export/include.rs:305-309`) while sharing the root's timeline and grid, so deriving a start per broadcast would leave a late-starting include unpadded relative to the root.
- Resolution rule for `master.m3u8` (and an additive `Broadcaster` / `export::vod::Playlist` alignment helper for direct Rust embedders):
  - Probe the earliest listable media start across all listed variants in the master (root plus included broadcasts, using metadata-only oldest lookups with zero media payload reads and ignoring variants that hold nothing in range).
  - Set `shared_start = max(requested_start, min_earliest_listable_start)` snapped to the root's segment grid.
  - Carry `shared_start` from the root master into every root and included variant's `media.m3u8` URL (for example via an alignment query parameter stripped from child `seg/` and `init` URLs, like `start`/`end` in `rs/moq-hls/src/server/routes.rs`). Each `media.m3u8` request still scans only its own rendition's frame tables (preserving `hls-archive-vod`'s single-rendition isolation) and resolves statelessly on any edge.
  - Standalone `media.m3u8` requests without an alignment anchor keep starting at the rendition's own first listable segment, never padding pruned retention history.
- When an aligned rendition's first listable segment starts later than `shared_start` (late-added rendition, late-starting included broadcast, or damaged oldest archive object), prepend grid-length leading `#EXT-X-GAP` rows covering `[shared_start, first_segment_start)` without emitting `EXT-X-MAP` before the first real media segment (as `vod.rs` already requires so `hls.js` does not hang on a mapped leading gap) and without adding a spurious `EXT-X-DISCONTINUITY` on the first real init.
- Enforce the VOD playlist segment bound (`MAX_SEGMENTS` in `vod.rs`, `1 << 17`): if leading padding plus listed segments exceeds `MAX_SEGMENTS`, fail with `Error::RangeTooLong` (HTTP 400). If a rendition has zero real segments in the requested range, keep returning `None` (HTTP 404) rather than an all-gap playlist.
- Design the leading gap padding together with the covered-row omission from Step 1 and verify their interaction in `hls.js` 1.7.5 (ensuring leading padding aligns the timeline cleanly, switches to a healthy variant at start, and allows ABR recovery onto the padded rendition once its media starts without lingering `fragGap` penalties).

### 3. Measure live playlists with GOPs longer than the segment grid (`rs/moq-hls/tests/integration/player.rs`, `test/video/`)

- Reproduce a multi-rendition live broadcast with 3 s GOPs on a 2 s segment grid in the Chromium `hls.js` 1.7.5 harness (`just test hls-player`) to observe whether live playlists suffer the same `fragGap` quality downgrade as VOD.
- If live playback does not downgrade quality, record the measurement in PR `## Validation` and leave live playlist grid numbering unchanged (preserving stateless cross-edge `EXT-X-MEDIA-SEQUENCE` agreement).
- If live playback does reproduce the quality downgrade, record the measured repro in PR `## Waiting` as a `Maintainer:` decision between counting live `EXT-X-MEDIA-SEQUENCE` apart from grid numbers (trading away stateless cross-edge sequence agreement) and sizing the segment grid to at least one GOP, rather than changing live numbering unilaterally.

### 4. Verification

- Unit and integration tests in `rs/moq-hls/src/export/archive_tests/vod.rs` and `rs/moq-hls/tests/integration/recording.rs`:
  - 3 s GOP and 5 s GOP (past `2 * segment_length`) with `GROUP_END`, plus 3.5 s GOP without `GROUP_END`, on a 2 s grid emit zero covered `#EXT-X-GAP` entries in finished VOD, set `#EXT-X-MEDIA-SEQUENCE:0`, preserve grid-numbered segment URIs that resolve on a cold server, and still emit `#EXT-X-GAP` for real unreadable-object spans and explicit pauses.
  - Growing recording with `--retention` pruned between reloads never shifts `EXT-X-MEDIA-SEQUENCE` backward on an incomplete (`!ENDLIST`) range playlist, and whole-recording VOD on a long-running retained archive (catalog at `t = 0`, oldest retained media near `23 h`) starts at `23 h` with zero bogus leading gap padding.
  - Staggered VOD starts across root variants (late-added rendition, damaged oldest archive object, and an initial catalog stamped one slot after the first media keyframe) and across an included broadcast (root at `t = 0`, include starting at `t = 20 s`) align to the root master's shared start, respect `Error::RangeTooLong` past `MAX_SEGMENTS`, and still return `None` when a range has no media for that rendition.
  - Existing single-rendition traffic isolation test (`playlists_download_no_media_and_segments_only_their_own`) still passes for `media.m3u8`.
- Real browser tests (`just test hls-player`, `test/video/vod.browser.ts` and live harness):
  - Healthy multi-rendition 3 s-GOP recording on a 2 s grid upgrades to the high rendition and stays there through `ended` with zero `fragGap` downgrades.
  - Staggered-start VOD master (damaged oldest object on one rendition, late-added rendition, and late-starting included broadcast) starts cleanly on either initial level, reaches `ended` reliably with zero `bufferAppendNoProgress` stalls, and plays media from the delayed rendition once available.
  - Live 3 s-GOP multi-rendition measurement on a 2 s grid.
- Run `just rs hls-conformance`, `just api-diff --deny --changed=origin/main`, and `just ci`.

Public API: additive VOD alignment helper on `Broadcaster` / `export::vod::Playlist` (no breaking changes). Wire: none. Stored format: none.

## Required

- [VOD and range HLS playlists over an archive in moq-hls](/quest/0.22.x/hls-archive-vod.md) - ships `Rendition::vod`, `?start=`/`?end=` routing, `timed_row`, and the VOD `hls.js` browser test

## Closes

- [#13638](https://github.com/moq-dev/moq/issues/13638)
- [#13639](https://github.com/moq-dev/moq/issues/13639)

## Related

- [moq-dev/moq#13609](https://github.com/moq-dev/moq/pull/13609) - open PR implementing `hls-archive-vod` where both issues were reproduced
- [Read catalog history on every live HLS export](/quest/0.22.x/hls-live-config-history.md) - sibling `0.22.x` `moq-hls` quest also built on `hls-archive-vod`
