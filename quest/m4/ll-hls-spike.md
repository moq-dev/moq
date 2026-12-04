# [M] Spike on-demand Low-Latency HLS export

## Goal

Prototype on-demand Low-Latency HLS parts, preload hints, and blocking playlist reloads for one live rendition in `moq-hls`, verify whether two exporters joining the same broadcast at different times serve identical bytes for the same part URL (including across a pause and a mixed `lite-06`/`lite-07` path), and benchmark startup/glass-to-glass latency, origin requests, and CPU against classic HLS in Safari and hls.js to decide whether to build production LL-HLS export.

Non-goals: shipping production LL-HLS export or changing public `moq-hls` API before the spike's results are reviewed.

## Plan

Decided 2026-12-01 (maintainer, `/quest-import` of [moq-dev/moq#10195](https://github.com/moq-dev/moq/issues/10195)):
- ✅ Place in `m4` (post-cut, gated on `0.22.0`) as a prototype/measurement spike (rejected: `m3`; closing as speculative; leaving open without a quest).

Implementation guidance:
- Build on the segment timing `hls-group-end-timing` settled (a segment lists once its last group ends, so its `S@d` and fragment share one end) so part hashes and segment boundaries start from a consistent timing baseline. Bytes may still differ behind a `lite-06` hop, which the maintainer accepted until those hops are gone. A CMAF passthrough track's `S@d` runs to the next group's start until [fmp4-passthrough-group-end](/quest/m3/fmp4-passthrough-group-end.md) lands.
- Prototype CMAF parts, `#EXT-X-PRELOAD-HINT`, and blocking playlist reload (`_HLS_msn`, `_HLS_part`) waking on new media for one live rendition while doing media work only on demand.
- Compare startup and glass-to-glass latency in Safari and hls.js against classic HLS, sweep viewer and rendition counts for origin requests and CPU, and compare part byte hashes across two staggered exporters (including a pause and mixed `lite-06`/`lite-07`).
- Present measurements and a build/drop recommendation to the maintainer before turning this into production code.

Public API: none (spike). Wire: none.

## Closes

- [#10195](https://github.com/moq-dev/moq/issues/10195)
