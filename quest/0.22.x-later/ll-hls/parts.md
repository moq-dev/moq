# [L] Cut HLS segments into byte-range parts

## Goal

Every `moq-hls` export segment is a run of CMAF fragments (its parts) cut on a
step of at most 500 ms back to back, every exporter cuts identical bytes for the
same segment whenever it joined, `server::Request` carries `Range` and the HTTP
server answers `Range` requests on a segment (including open-ended ranges for an
unfinished segment using framing verified against Safari and hls.js, and
aborting a growing response if the segment is cut short), and `grid::RULES`
bumps from `3` to `4` so multi-fragment bytes never share a segment URL with
single-fragment segments while unknown segment tags answer `404` immediately. No
playlist lists parts yet.

## Plan

See [the epic's decisions](/quest/0.22.x-later/ll-hls/README.md#plan).

- **Part cut (decode time, per-part duration).** A segment of length `S` (the
  grid's, from the catalog's `sync.interval`) derives a part step `P = S / n`
  with `n` the fewest parts keeping `P <= 500 ms`. Only cut or expose parts for
  a group once the grid has placed that group into a segment (an off-grid group
  is unplaced until its end is known or one of its frames crosses the next grid
  line). Walking frames in decode order by decode time (DTS) from each part's
  first sample, close a part before the first frame whose decode duration from
  that part's start reaches `P`, starting the next part at that frame. Running
  per-part in decode order keeps parts contiguous across B-frame reordering,
  avoids stretching part 0 when a GOP starts before its grid line, ensures
  every edge cuts at the same frame, and keeps constant-rate non-final parts
  uniform at low frame rates (for example, 5 fps yields 600 ms non-final parts
  rather than alternating 600 ms and 400 ms parts that breach the 85%
  `PART-TARGET` floor). A segment longer than `S` gets more parts; only its
  final part may be short.
- **Deterministic bytes.** Each part is one `moof`+`mdat` whose byte length
  depends only on its sample sizes, with `sequence_number` and `tfdt` derived
  solely from the segment number, part index, and samples. Two exporters
  joining at different times, across a pause, and on untimed (moq-lite 05/06
  hop, container-timed) tracks serve identical part and segment bytes (moq-lite
  06 hops may differ, as
  [hls-group-end-timing](https://github.com/moq-dev/moq/pull/10690) already
  accepted). DASH, `--output` recordings, and whole-segment `GET`s serve the
  same multi-fragment bytes. Verify `moq import hls` still imports the new
  export.
- **Streaming, `Range`, and abort semantics.** Add a pull-based handle on
  `Rendition` (beside `Rendition::segment`, which keeps returning a finished
  segment whole) that yields a segment's parts as they are cut, sharing one cut
  among concurrent readers the way `coalesce` shares a segment fetch today. Cut
  parts only on demand, from the media the exporter already follows. Add a
  `range` field to `server::Request` (`#[non_exhaustive]`, additive) and parse
  `Range` in `Server::router` so embedders using `Server::respond` can serve
  byte-range parts.
  - Closed ranges (`bytes=a-b`): wait until byte `b` is cut (or the segment
    ends), then answer `206 Partial Content` with valid `Content-Range`, or
    `416` when `a` is past a finished segment's end.
  - Open-ended ranges (`bytes=a-`) on an unfinished segment: do not use RFC
    8673 and do not send a single-part `206` whose final byte offset is unknown
    before sending headers. Test empirically what HTTP status and
    `Content-Range` framing Safari (AVPlayer) and hls.js accept on a growing
    segment following a `BYTERANGE-START` preload hint (for example, holding
    until the hinted part finishes and answering `206` with
    `Content-Range: bytes a-(a+len-1)/*` for that part versus streaming a
    chunked `200`), and implement the valid HTTP framing both players accept.
  - Mid-segment cut on reconfigure or takeover: if a segment whose parts have
    already been listed or streamed is cut short by a reconfigure or publisher
    takeover, abort any growing HTTP response body (error/reset the stream
    rather than ending it cleanly) so no CDN or client cache stores a truncated
    segment as complete.
- **Segment URL versioning (`grid::RULES`).** Bump `grid::RULES` in
  `rs/moq-hls/src/export/grid.rs` from `3` to `4`. Every segment URL already
  hashes `grid::RULES` into its tag (`seg/{tag}.{segment}.m4s`), init URLs
  already hash their bytes, and `export::token()`, archive keys, and `Route`
  path grammar stay unchanged. Update segment lookup so a request carrying an
  unknown segment tag (not matching the rendition's current or retained
  predecessor tags) answers `404` immediately instead of waiting `READY_TIMEOUT`
  (5 s), so future `RULES` bumps never stall during mixed rollouts.
- **Verification.**
  - Property test cutting the same broadcast in two exporters that join at
    random points, pause, and resume, asserting identical part boundaries and
    bytes.
  - Mixed-protocol part-hash comparison across a `lite-06`/`lite-07` path
    alongside the staggered-join test, recording any expected divergence.
  - Differential check decoding each segment's multi-fragment parts and its old
    single-fragment form, asserting identical samples, timing, and metadata.
  - HTTP tests covering `Server::respond` with `Range` (closed, open-ended,
    out-of-range `416`), immediate `404` on unknown segment tags, and aborting
    a growing segment response on reconfigure or takeover.
  - Update `doc/bin/hls.md`.

Public API: additive (a streaming segment handle on `Rendition`; `range` on
`server::Request`). Wire: none.

## Hosts

- macos - test Safari (AVPlayer) acceptance of open-ended `Range` framing on a growing segment

## Related

- [Serve LL-HLS playlists](/quest/0.22.x-later/ll-hls/playlist.md) - lists these parts
