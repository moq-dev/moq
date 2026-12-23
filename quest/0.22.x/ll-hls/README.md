# Low-Latency HLS export

## Goal

`moq export hls` serves Low-Latency HLS for live broadcasts: byte-range parts on
a step of at most 500 ms, preload hints, blocking playlist reloads, rendition
reports, and delta updates, which a stock player (Safari, hls.js in
`lowLatencyMode`) plays at lower glass-to-glass latency than classic HLS, with
every exporter serving identical bytes for a URL so a CDN in front of export
caches them. This unblocks `moq.pro`'s LL-HLS edge.

Non-goals: LL-HLS import (`moq import hls` keeps reading only whole segments),
low-latency DASH, part tags in `--output` recordings, and any MoQ wire change.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan` and `/quest-advice` revision):

- ✅ Build production LL-HLS export now and fold the spike's measurements into
  its validation (rejected: keeping the measurement spike as a gate before any
  production quest; also planning LL-HLS import; dropping LL-HLS and closing
  [#10195](https://github.com/moq-dev/moq/issues/10195)). Why: `moq.pro`'s
  LL-HLS edge waits on upstream export, and the spike's open question,
  identical bytes across staggered exporters, is answered by testing the
  production cut directly.
- ✅ Part steps of at most 500 ms, derived from the catalog with no knob: each
  segment's media splits into parts on a step `P = S / n` with `n` the fewest
  parts keeping `P <= 500 ms` (2 s gives 4 x 500 ms, 1.2 s gives 3 x 400 ms)
  (rejected: a 333 ms or 1 s cap; an operator knob, which would need the length
  in every part URL).
- ✅ Parts are byte ranges of their segment: a segment is its parts' CMAF
  fragments back to back, an `EXT-X-PART` names `BYTERANGE=<len>@<offset>` of
  the segment URL, and the preload hint names an open-ended `BYTERANGE-START`.
  Condition for the edge: `moq.pro`'s Worker fills each segment once per PoP
  with a plain streaming GET (extending its `fanOut` fill) and slices `Range`
  responses itself, so export streams plain GETs of an unfinished segment
  part by part as well as `Range` requests. Because RFC 8673 does not fit
  growing `bytes=a-` preload hints, the exact HTTP status and `Content-Range`
  Safari (AVPlayer) and hls.js accept on an unfinished segment is tested
  empirically rather than assumed from the RFC (rejected: a separate URL per
  part, which keeps single-fragment segment bytes but makes a CDN store media
  twice and a player request every part separately).
- ✅ Version the new multi-fragment segment bytes by bumping `grid::RULES` from
  `3` to `4` (revising the earlier `v1` path-segment pick after `/quest-advice`
  review): every segment URL already hashes `grid::RULES` into its tag
  (`seg/{tag}.{segment}.m4s`), init URLs already hash their bytes, and
  `export::token()` and `moq export archive` keys stay unchanged. Encode the
  rules version directly in the segment tag (for example `r4-{hash}`) so new
  exporters answer `404` immediately on a rules-version mismatch while keeping
  the `indexed` wait for lagging reconfigure or cut-segment tags of the current
  rules version; the one-time mixed-rollout cost is that already-released
  0.22.0 exporters hold an unknown tag for 5 s before answering `404`
  (rejected: a `v1` path segment after `@{token}`, which changes every HLS and
  DASH URL shape; hashing a version into a separate HLS-only token; bumping
  `token()` itself; renaming only the segment path; keeping segment URLs
  unchanged across the byte-format change).
- ✅ Always on, with no config: every live media playlist lists parts and
  accepts blocking reloads, and the player decides whether to play low latency
  (rejected: an `export::Config` switch defaulting on or off).
- ✅ Always advertise delta updates, with `CAN-SKIP-UNTIL` at six target
  durations, RFC 8216bis's minimum, and parts still listed for three (decided
  2026-12-22, replacing the 2026-12-07 pick of a boundary under that minimum:
  Safari and AVPlayer refuse to play any playlist advertising less, and fail on
  a delta that skips closer to live). Windows over six target durations, such as
  DVR, get real deltas; the default window keeps full playlists unless segments
  are about 1 s (rejected: dropping delta updates; advertising them only for
  windows over six target durations; shrinking `EXT-X-TARGETDURATION` below
  twice the segment, which the grid's whole-GOP segments can exceed). The
  `--window` default stays 16 s, bounded by the 30 s media max age.

`EXT-X-TARGETDURATION` stays twice the segment: segments are whole GOPs, so
the GOP containing a grid line can stretch one by up to an interval, and
metadata subscriptions change none of that.

## Closes

- [#10195](https://github.com/moq-dev/moq/issues/10195)
