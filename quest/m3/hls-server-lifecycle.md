# [M] Upgrade moq_hls::Server with metadata indexing, idle eviction, scoping hooks, cold-edge lookup, and transmux coalescing

## Goal

`moq-hls` indexes unwatched timed, catalog-described live renditions over
metadata-only subscriptions so zero media payload bytes cross the relay mesh
for them until an HTTP client requests a segment (retaining payload probing
only for scale-less/legacy tracks, containers whose wire time is not one
sample's presentation time, and video renditions that can resize in band); `moq_hls::Server` supports idle
eviction and per-request embedder scoping/hooks so downstream gateways delegate
to `Server` instead of duplicating broadcaster pools; cold edges wait or fetch
on demand instead of returning spurious 404s before `WatchMedia` finishes
indexing; and concurrent requests for the same segment share one fetch and
transmux pass.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS audit):

- ✅ Upgrade `moq_hls::Server` with idle eviction and scoping/hooks so
  embedders delegate to `Server` (rejected: keeping a parallel custom pool in
  embedders and exposing `include`/`identity` checks on `Broadcaster`).
- ✅ Fix cold-edge segment 404s (rejected: relying on player retries).
- ✅ Switch `WatchMedia` to metadata-only subscriptions now that
  `broadcast::Consumer::meta` ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) lands in `m2`.

Scope in `rs/moq-hls`:

1. **Metadata-only live indexing (`src/export/rendition.rs`):**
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
     [moq-dev/moq#9699](https://github.com/moq-dev/moq/pull/9699)).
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
       watcher, combine wire `GROUP_END` / `SUBSCRIBE_DROP(SKIP)` with marker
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
2. **Idle eviction and embedder hooks on `moq_hls::Server` (`src/server/`):**
   - Add configurable idle eviction to `Server`'s broadcaster pool so
     long-lived streams tear down subscriptions when no HTTP requests arrive.
   - Expose per-request scoping/hooks on `Server` (tenant/origin scoping,
     live-only mode without lingering tail, rejecting `Minted` identities,
     auth/error mapping, packaging/query stamping) so embedders get `include`
     routing and hashed `Identity` validation on `Media`, `Init`, and `Segment`
     requests without reimplementing pooling.
3. **Cold-edge segment lookup (`src/export/rendition.rs`, `src/server/routes.rs`):**
   - When `rendition.segment(&id)` misses on a newly opened broadcaster (where
     `broadcaster.ready()` fired as soon as another rendition, typically audio,
     listed one segment), wait boundedly for that rendition's `WatchMedia` to
     index the requested segment (or fetch on demand by grid time via bounded
     `SUBSCRIBE`) instead of returning an immediate synchronous 404.
4. **Segment transmux coalescing (`src/export/rendition.rs`):**
   - Coalesce concurrent `Rendition::segment()` requests for the same segment
     so N concurrent viewers or cache PoPs trigger one group fetch and one
     fMP4 transmux pass. Key the shared work by the resolved owner row and the
     publisher run (`Id.generation`), not `(rendition, tag, segment)`: a
     restart reuses tags and segment numbers on the same `Rendition`, so a
     new-run request could join an old-run fetch. Each waiter still runs its
     own `authorize()` and generation check on the shared result.

Public API: additive `moq_hls::Server` eviction/hook configuration and
request-routing entry points, and an additive ordered metadata reader in
`moq-net` and `js/net`. Wire: none beyond
metadata subscriptions and
the Identity rename ([moq-dev/moq#9720](https://github.com/moq-dev/moq/pull/9720)).
