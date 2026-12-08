# [M] Index unwatched HLS renditions over metadata-only subscriptions

## Goal

`moq-hls` indexes unwatched timed, catalog-described live renditions over metadata-only subscriptions using `meta::Subscriber::ordered()`, so zero media payload bytes cross the relay mesh for them until an HTTP client requests a segment. Payload probing stays only for scale-less or legacy tracks, CMAF passthrough containers whose wire time is not one sample's presentation time, video renditions that can resize in band, and ambiguous stop-marker candidates (whose probe reads are counted apart from segment reads).

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit): ✅ switch `WatchMedia` to metadata-only subscriptions now that `broadcast::Consumer::meta` ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) landed.

Decided 2026-12-01 (maintainer, `/quest-import` of [#10151](https://github.com/moq-dev/moq/issues/10151)): ✅ split out of the HLS server lifecycle quest ([moq-dev/moq#10343](https://github.com/moq-dev/moq/pull/10343)) so server work landed first.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ extract the shared `moq-net`/`@moq/net` metadata-serving and ordered metadata reader prerequisites into [moq-net-meta-serving](/quest/0.22.x/moq-net-meta-serving.md), chain [hls-archive-vod](/quest/m3/hls-archive-vod.md) directly after this quest, and fix the stale `Container::Cts` note (`rs/moq-hls/src/export/rendition.rs:454-459` `gridded()` already rejects `Container::Cts` with `UnsupportedContainer("cts")`).

**Metadata-only live indexing (`rs/moq-hls/src/export/rendition.rs`):**
- Switch `WatchMedia` to `meta::Subscriber::ordered()` (from [moq-net-meta-serving](/quest/0.22.x/moq-net-meta-serving.md)) on timed lite-07 tracks whose catalog describes codec configuration, so opening `master.m3u8` or watching one rung pulls zero media payload bytes for other timed, catalog-described renditions across the relay mesh.
- Account explicitly for every payload-derived fact `WatchMedia` currently decodes so nothing regresses:
  - **Sample PTS & `Reach` (`rendition.rs`, `Reach::add`/`finish`):** use wire frame timestamps and `GROUP_END` (`group.end()`) for group start/end and reach on containers where one frame is one sample and the wire time is its presentation time (legacy, raw, LOC). A CMAF passthrough frame holds several samples stamped by its earliest PTS, so CMAF keeps a payload or timing-probe path, as do scale-less or legacy (`lite-06` / `moq-transport`) tracks that carry no wire timestamps. (`Container::Cts` is already rejected by `gridded()` in `rendition.rs:454-459`.)
  - **Pauses and container stop markers:** leave `moq-mux`'s publisher discontinuity contract untouched so legacy (`lite-06` / `moq-transport`) and JS subscribers keep receiving hang-04 pause markers. In `WatchMedia`'s metadata watcher, combine wire `GROUP_END` and `Ordered::is_skipped` (which already reports publisher-declared `SUBSCRIBE_SKIP` spans without folding them into `Item::Gap`) with candidate marker detection by tiny declared wire size (accounting for LOC variable-length headers, per [moq-dev/moq#9699](https://github.com/moq-dev/moq/pull/9699)) and probe only those ambiguous candidates. A probe fetches the whole group (`fetch_group` has no end; `group::Consumer::with_range` moves only the local cursor), so count probe reads apart from segment reads.
  - **Resized video hand-over:** choose which renditions to probe by codec and sample entry, not merely whether the catalog has a `description`: `Muxer::picture_size` (`rs/moq-mux/src/container/fmp4/muxer.rs`) reads in-band sizes for `avc3`/`hev1` even beside an `avcC`/`hvcC`, and AV1 frames can override sequence size. Probe `avc3`/`hev1`, Annex-B/inline parameter sets, VP8, VP9, and AV1; skip probing only for `avc1`/`hvc1` renditions whose size `description` fixes.

Public API: none (internal `moq-hls` indexing optimization). Wire: none beyond metadata subscriptions.

## Required

- [Public metadata-copy serving and ordered metadata reader](/quest/0.22.x/moq-net-meta-serving.md) - provides `meta::Subscriber::ordered()` with `is_skipped`

## Related

- [Zero-payload archive and VOD HLS indexing](/quest/m3/hls-archive-vod.md) - extends this metadata-only indexing to VOD and `[start, end)` archive playlists
