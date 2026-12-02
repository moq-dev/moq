# [L] Index unwatched HLS renditions over metadata-only subscriptions

## Goal

`moq-hls` indexes unwatched timed, catalog-described live renditions over
metadata-only subscriptions, so zero media payload bytes cross the relay mesh
for them until an HTTP client requests a segment. Payload probing stays only
for scale-less or legacy tracks, containers whose wire time is not one
sample's presentation time, video renditions that can resize in band, and an
ambiguous stop-marker candidate, whose probe fetches its whole group and so
may pull media; probe reads are counted apart from segment reads.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit): ✅ switch
`WatchMedia` to metadata-only subscriptions now that
`broadcast::Consumer::meta` ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) lands in `m2`.

Decided 2026-12-01 (maintainer, /quest-import of
[#10151](https://github.com/moq-dev/moq/issues/10151)): ✅ split out of the
[HLS server lifecycle](/quest/m3/hls-server-lifecycle.md) quest so its server
work lands without this part (rejected: one PR held until the meta
prerequisites land), since this part waits on `meta::Group::end()` and a new
ordered metadata reader.

**Metadata-only live indexing (`rs/moq-hls/src/export/rendition.rs`):**

- Switch `WatchMedia` to a metadata-only subscription on timed lite-07
  tracks whose catalog describes codec configuration, so opening
  `master.m3u8` or watching one rung pulls zero media payload bytes for
  other timed, catalog-described renditions across the relay mesh.
- Prerequisite in `moq-net` (Rust and JS): an ordered metadata reader, such
  as `meta::Subscriber::ordered()` yielding groups and gaps through the
  same `track::Ordered` logic, beside `meta::Group::end()` from
  [meta API ergonomics](/quest/m3/meta-api-ergonomics-and-deflate.md).
  `WatchMedia` relies on the key-ordered cursor, and the metadata
  subscriber offers only arrival-order `poll_recv_group`
  (`rs/moq-net/src/model/meta.rs`), so a later group arriving first would
  reset the playlist window, and the watcher could not tell a declared skip
  from missing media (found re-reviewing
  [moq-dev/moq#9690](https://github.com/moq-dev/moq/pull/9690) and
  [moq-dev/moq#9699](https://github.com/moq-dev/moq/pull/9699)). The
  ordered reader reports a declared skip as its own item, distinct from a
  dropped group or other gap: today `track::Ordered`'s `Item::Gap` ends both
  with `StreamError::NotFound`, so it does not qualify. That is the
  declared-skip item [HLS archive VOD](/quest/m3/hls-archive-vod.md) also
  plans for `track::Ordered`; whichever quest lands first adds it, and the
  other uses it.
- Account explicitly for every payload-derived fact `WatchMedia` currently
  decodes so nothing regresses:
  - **Sample PTS & `Reach` (`rendition.rs`, `Reach::add`/`finish`):** use
    wire frame timestamps and `GROUP_END` (`group.end()`) for group
    start/end and reach only on containers where one frame is one sample
    and the wire time is its presentation time (legacy, raw, LOC). A cts
    track's wire time and `GROUP_END` are DTS, with the presentation offset
    in the payload, and a CMAF passthrough frame holds several samples
    stamped by its earliest PTS, so those renditions keep a payload or
    timing-probe path, as do scale-less or legacy (`lite-06` /
    `moq-transport`) tracks that carry no wire timestamps.
  - **Pauses and container stop markers:**
    leave `moq-mux`'s publisher discontinuity contract untouched so legacy
    (`lite-06` / `moq-transport`) and JS subscribers keep receiving
    hang-04 pause markers on the shared track. In `WatchMedia`'s metadata
    watcher, combine wire `GROUP_END` / `SUBSCRIBE_SKIP` with marker
    detection from what metadata already reports: recognize candidate
    discontinuity or trailing stop markers by their tiny declared wire size
    (accounting for LOC variable-length headers, not only fixed empty-frame
    sizes; noted from [moq-dev/moq#9699](https://github.com/moq-dev/moq/pull/9699))
    and probe only those candidates when ambiguous. A probe fetches the
    whole group (`fetch_group` has no end, and
    `group::Consumer::with_range` moves only the local cursor), so it may
    pull real media frames on a cold edge; count probe reads apart from
    segment reads rather than promise zero media.
  - **Resized video hand-over:** choose which renditions to probe by codec
    and sample entry, not by whether the catalog has a `description`:
    `Muxer::picture_size` (`rs/moq-mux/src/container/fmp4/muxer.rs`) reads
    in-band sizes for avc3/hev1 even beside an avcC/hvcC, and an AV1 frame
    can override its sequence size. Probe avc3/hev1, Annex-B or inline
    parameter sets, VP8, VP9, and AV1, and skip only avc1/hvc1 renditions
    whose size the description fixes.

Public API: an additive ordered metadata reader in `moq-net` and `js/net`, and the declared-skip item unless HLS archive VOD added it first.
Wire: none beyond metadata subscriptions.

## Required

- [Meta API ergonomics](/quest/m3/meta-api-ergonomics-and-deflate.md) - `meta::Group::end()`

## Related

- [HLS server lifecycle](/quest/m3/hls-server-lifecycle.md) - the server half, split from this quest
