# [L] Cut HLS segments into byte-range parts

## Goal

Every `moq-hls` export segment is a run of about-500 ms CMAF fragments (its
parts) back to back, every exporter cuts the same bytes for the same segment
whenever it joined, the HTTP server answers `Range` requests on a segment,
including an open-ended range of a segment still being cut, which streams each
part as it completes, and every HLS and DASH URL sits under a URL-format
version so these bytes never share a URL with today's single-fragment
segments. No playlist lists parts yet.

## Plan

See [the epic's decisions](/quest/0.22.x-later/ll-hls/README.md#plan).

- **Part step.** A segment of length `S` (the grid's, from the catalog's
  `sync.interval`) splits on a step `P = S / n` with `n` the fewest parts
  keeping `P` at most 500 ms. The step runs from the segment's first sample,
  not its grid line, since a segment whose GOP starts before its line would
  otherwise stretch its first part. Walking frames in decode order, a part
  ends before the first frame whose timestamp reaches its next step, so parts
  stay contiguous in decode order across B-frame reordering, and every edge
  cuts at the same frame. A segment longer than `S` (a GOP starting up to an
  interval before its line) gets more parts; its last part may be short.
- **Bytes.** Each part is one `moof`+`mdat` with a `sequence_number` and `tfdt`
  that depend only on the segment number, part index, and samples, so two
  exporters that joined at different times, across a pause, and on untimed
  (moq-lite 05/06 hop, container-timed) tracks serve identical part and
  segment bytes (moq-lite 06 hops may differ, as
  [hls-group-end-timing](https://github.com/moq-dev/moq/pull/10690) already
  accepted). DASH, `--output` recordings, and whole-segment `GET`s serve the
  same multi-fragment bytes. Check that `moq import hls` of the new export
  still imports.
- **Streaming.** Add a pull-based handle on `Rendition` (beside
  `Rendition::segment`, which keeps returning a finished segment whole) that
  yields a segment's parts as they are cut, sharing one cut among concurrent
  readers the way `coalesce` shares a segment fetch today. Cut parts only on
  demand, from the media the exporter already follows. The server maps
  `Range: bytes=a-b` and `bytes=a-` onto it, answering `206` with the cut
  bytes, waiting for parts not yet cut, and ending an open-ended range at the
  segment's end. A part offset is only knowable once earlier parts are cut,
  so a range starting past what is cut waits, and one past a finished
  segment's end answers `416`.
- **URL version.** Put the URL-format version (`v1`, or whatever reads best)
  as its own path segment after `@{token}` for every rendition, init, and
  segment URL the multivariant playlist and DASH manifest list, includes
  included. `export::token()` and archive keys stay unchanged. A request
  without the version, or with another one, answers `404` like a URL of a
  stream no longer served, so a player reloads the multivariant playlist.
  `Route`'s types are `#[non_exhaustive]`, so the parse change is additive.
- **Verification.** A property test cuts the same broadcast in two exporters
  that join at random points, pause, and resume, and asserts identical part
  boundaries and bytes. A second, differential check decodes each segment's
  parts and its old single-fragment form and asserts the same samples, timing,
  and metadata. Update `doc/bin/hls.md`.

Public API: additive (a streaming segment handle; route parsing). Wire: none.
HTTP URLs: every HLS and DASH URL moves under a version segment once.

## Related

- [Serve LL-HLS playlists](/quest/0.22.x-later/ll-hls/playlist.md) - lists these parts
