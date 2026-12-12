# [L] Cut HLS segments into byte-range parts

## Goal

Every `moq-hls` export segment is a run of CMAF fragments (its parts) cut on a
step of at most 500 ms back to back, every exporter cuts identical bytes for the
same segment whenever it joined, `server::Request` carries `Range` and the HTTP
server streams an unfinished segment part by part on both plain `GET` and
`Range` requests (using open-ended `Range` framing verified against Safari and
hls.js, aborting a growing response if the segment is cut short, and keeping
already-advertised closed part ranges reachable on a resize cut), and
`grid::RULES` bumps from `3` to `4` with a readable rules prefix on the segment
tag so mismatched-rules tags answer `404` immediately without breaking the
`indexed` wait for current-rules tags. No playlist lists parts yet.

## Plan

See [the epic's decisions](/quest/0.22.x/ll-hls/README.md#plan).

- **Part cut and placement (decode time, per-part duration).** A segment of
  length `S` (the grid's, from the catalog's `sync.interval`) derives a part
  step `P = S / n` with `n` the fewest parts keeping `P <= 500 ms`.
  - **Segment-start proof and placement.** Only list, hint, or serve parts for
    an open segment once the grid has both placed its group into that segment
    and proved the segment's start (`Open::whole` in `rs/moq-hls/src/export/grid.rs`,
    the same proof the finished-segment path requires): a cold exporter joining
    mid-segment after the grid line could otherwise advertise different bytes
    at offset 0 than an exporter that saw an earlier group in the same slot.
    Because a group starting more than `S / 16` past a grid line stays pending
    until its end is known or one of its frames crosses the next line, off-grid
    publishers hold that group's parts until placement (up to that grid-offset
    delay), while grid-aligned publishers expose parts as soon as each part
    completes.
  - **Decode-order cutting.** Walking frames in decode order by decode time
    (DTS) from each part's first sample, close a part before the first frame
    whose decode duration from that part's start reaches `P`, starting the next
    part at that frame. Running per-part in decode order keeps parts contiguous
    across B-frame reordering, avoids stretching part 0 when a GOP starts
    before its grid line, ensures every edge cuts at the same frame, and keeps
    constant-rate non-final parts uniform at low frame rates (for example,
    5 fps yields 600 ms non-final parts rather than alternating 600 ms and
    400 ms parts that breach the 85% `PART-TARGET` floor). A segment longer
    than `S` gets more parts; only its final part may be short.
- **Deterministic bytes and causal timing.** Each part is one `moof`+`mdat`
  with `sequence_number` and `tfdt` derived solely from the segment number,
  part index, and samples. Compute part byte lengths and offsets directly from
  the exact fragment layout written by the muxer (accounting for per-part
  composition offsets when nonzero and any per-sample flags), never from raw
  sample sizes alone. Define causal duration inference so each part's sample
  timing becomes final before publication (preventing a later B-frame in a
  subsequent part of a streaming Legacy track from retroactively altering
  already-published sample durations). Two exporters joining at different
  times, across a pause, and on untimed (moq-lite 05/06 hop, container-timed)
  tracks serve identical part and segment bytes (moq-lite 06 hops may differ,
  as [hls-group-end-timing](https://github.com/moq-dev/moq/pull/10690) already
  accepted). DASH, `--output` recordings, and whole-segment `GET`s serve the
  same multi-fragment bytes. Verify `moq import hls` still imports the new
  export.
- **Streaming, `Range`, and abort semantics.** Add a pull-based handle on
  `Rendition` (beside `Rendition::segment`, which keeps returning a finished
  segment whole for callers like `--output` recording) that yields a segment's
  parts as they are cut, sharing one cut among concurrent readers the way
  `coalesce` shares a segment fetch today. Cut parts only on demand, from the
  media the exporter already follows. Add a `range` field to `server::Request`
  (`#[non_exhaustive]`, additive) and parse `Range` in `Server::router` so
  embedders using `Server::respond` can serve byte-range parts.
  - **Plain whole-segment `GET` (`Range` absent):** when the requested segment
    is open and `whole`, stream its parts as each completes (`200 OK`, chunked)
    so an edge cache (such as `moq.pro`'s Worker `fanOut`) can fill each
    segment once per PoP at part latency and slice `Range` responses locally.
    Finished segments answer as today.
  - **Closed ranges (`bytes=a-b`):** wait until byte `b` is cut (or the segment
    ends), then answer `206 Partial Content` with valid `Content-Range`, or
    `416` when `a` is past a finished segment's end.
  - **Open-ended ranges (`bytes=a-`) on an unfinished segment:** do not use RFC
    8673 and do not send a single-part `206` whose final byte offset is unknown
    before sending headers. Test empirically what HTTP status and
    `Content-Range` framing Safari (AVPlayer) and hls.js accept on a growing
    segment following a `BYTERANGE-START` preload hint (for example, holding
    until the hinted part finishes and answering `206` with
    `Content-Range: bytes a-(a+len-1)/*` for that part versus streaming a
    chunked `200`), and implement the valid HTTP framing both players accept.
  - **Mid-segment cut on reconfigure or takeover:** if a segment whose parts
    have already been listed or streamed is cut short by a reconfigure or
    publisher takeover, abort any growing response body (plain `GET` or
    open-ended `Range`) by erroring/resetting the stream rather than ending it
    cleanly, so no CDN or client cache stores a truncated segment as complete.
    For a resize cut that gives the finished cut segment a new `segments::cut`
    tag, keep already-advertised closed part ranges reachable at the original
    tag URL for the playlist window while serving the cut segment as a complete
    resource only at its new tag URL.
- **Segment URL versioning (`grid::RULES`).** Bump `grid::RULES` in
  `rs/moq-hls/src/export/grid.rs` from `3` to `4` and encode the rules version
  as a parseable prefix on the segment tag (for example `r4-{hash}`, staying
  within the existing `seg/[{generation}.]{tag}.{segment}.m4s` filename grammar
  with no path or `Route` change). Init URLs already hash their bytes, and
  `export::token()` and archive keys stay unchanged. Answer `404` immediately
  only when a segment URL carries a different rules version (including old
  unprefixed `RULES = 3` tags), while keeping the `READY_TIMEOUT` (`indexed`)
  wait for unknown tags carrying the current rules version (such as lagging
  reconfigure or `segments::cut` tags on a cold exporter).
- **Verification.**
  - Property test cutting the same broadcast in two exporters that join at
    random points (including mid-segment after a grid line to exercise
    `Open::whole`), pause, and resume, asserting identical part boundaries and
    bytes.
  - Mixed-protocol part-hash comparison across a `lite-06`/`lite-07` path
    alongside the staggered-join test, recording any expected divergence.
  - Differential check decoding each segment's multi-fragment parts and its old
    single-fragment form, asserting identical samples, timing, and metadata
    whenever the input supplies explicit or monotonic timing (matching the
    causal duration-inference rule on streaming Legacy B-frame inputs).
  - HTTP tests covering `Server::respond` with plain streaming `GET` on open
    segments, `Range` (closed, open-ended, out-of-range `416`), immediate `404`
    on mismatched-rules tags vs `indexed` wait on current-rules reconfigure/cut
    tags, aborting growing responses on reconfigure or takeover, and keeping
    advertised closed ranges reachable at the original tag after a resize cut.
  - Update `doc/bin/hls.md`.

Public API: additive (a streaming segment handle on `Rendition`; `range` on
`server::Request`). Wire: none.

## Hosts

- macos - test Safari (AVPlayer) acceptance of open-ended `Range` framing on a growing segment

## Related

- [Serve LL-HLS playlists](/quest/0.22.x/ll-hls/playlist.md) - lists these parts
- [Prove moq-hls export grid, segment window, and driver invariants with kla](/quest/0.22.x/kla-non-core/hls-export.md) - if already landed, preserve and extend the proved `grid`/`segments` `kla` invariants when bumping `grid::RULES` to 4 and adding open-segment parts
