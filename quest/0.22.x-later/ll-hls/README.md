# Low-Latency HLS export

## Goal

`moq export hls` serves Low-Latency HLS for live broadcasts: byte-range parts of
about 500 ms, preload hints, blocking playlist reloads, rendition reports, and
delta updates, which a stock player (Safari, hls.js in `lowLatencyMode`) plays
at lower glass-to-glass latency than classic HLS, with every exporter serving
identical bytes for a URL so a CDN in front of export caches them. This
unblocks `moq.pro`'s LL-HLS edge.

Non-goals: LL-HLS import (`moq import hls` keeps reading only whole segments),
low-latency DASH, part tags in `--output` recordings, and any MoQ wire change.

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`):

- ✅ Build production LL-HLS export now and fold the spike's measurements into
  its validation (rejected: keeping the measurement spike as a gate before any
  production quest; also planning LL-HLS import; dropping LL-HLS and closing
  [#10195](https://github.com/moq-dev/moq/issues/10195)). Why: `moq.pro`'s
  LL-HLS edge waits on upstream export, and the spike's open question,
  identical bytes across staggered exporters, is answered by testing the
  production cut directly.
- ✅ Parts of at most 500 ms, derived from the catalog with no knob: each
  segment's media splits into parts on a 500 ms-or-shorter step (the segment
  length divided by the fewest parts that keep each at most 500 ms: 2 s gives
  4 x 500 ms, 1.2 s gives 3 x 400 ms) (rejected: a 333 ms or 1 s cap; an
  operator knob, which would need the length in every part URL).
- ✅ Parts are byte ranges of their segment: a segment is its parts' CMAF
  fragments back to back, an `EXT-X-PART` names `BYTERANGE=<len>@<offset>` of the
  segment URL, and the preload hint names an open-ended `BYTERANGE-START` that
  streams the segment's remaining parts as they are cut (rejected: a separate
  URL per part, which keeps today's segment bytes but makes a CDN store media
  twice and a player request every part separately).
- ✅ The changed segment bytes get new URLs through a URL-format version in its
  own path segment after the stream's token (for example
  `@{token}/v1/{kind}/{rendition}/...`), bumped by any later byte-format
  change; `export::token()` and `moq export archive` keys stay as they are
  (rejected: hashing a version into a separate HLS-only token, which breaks
  the documented match between a recording's key and its HLS URLs; bumping
  `token()` itself, which re-keys new recordings; renaming only the segment
  path, a one-off for each future format change; keeping URLs and accepting a
  rollout window, during which a CDN holding old single-fragment bytes answers
  new byte ranges with garbage).
- ✅ Always on, with no config: every live media playlist lists parts and
  accepts blocking reloads, and the player decides whether to play low latency
  (rejected: an `export::Config` switch defaulting on or off).
- ✅ Always advertise delta updates, choosing `CAN-SKIP-UNTIL` for usefulness
  rather than the spec's minimum of six target durations (rejected: dropping
  delta updates, since at the default 16 s `--window` the spec's 24 s minimum
  never skips a segment; advertising them only for windows over six target
  durations; shrinking `EXT-X-TARGETDURATION` below twice the segment, which
  the grid's whole-GOP segments can exceed). The `--window` default stays
  16 s, bounded by the 30 s media max age.

`EXT-X-TARGETDURATION` stays twice the segment: segments are whole GOPs, so
the GOP containing a grid line can stretch one by up to an interval, and
metadata subscriptions change none of that.

## Closes

- [#10195](https://github.com/moq-dev/moq/issues/10195)
