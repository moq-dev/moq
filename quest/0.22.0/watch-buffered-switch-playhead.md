# [S] Join buffered rendition switches at the playhead in @moq/watch

## Goal

When a buffered `<moq-watch>` (nonzero `lookahead`) switches video renditions within one identity, subscribe the replacement rendition at the outgoing playhead's lag behind the newest received frame instead of cold-joining at `delay + lookahead`, so ABR switches mid-burst avoid downloading and decoding frames already played.

## Plan

Found in review of [moq-dev/moq#11043](https://github.com/moq-dev/moq/pull/11043), which sets every buffered `Rendition`'s `#delay` in `js/watch/src/video/decoder.ts:671` to `{ min: maxDelay, max: maxDelay }`, oldest group first. On a continuous stream that lands at the playhead, because a buffered mid-stream join plays `maxDelay` behind. Mid-burst (such as a reply written faster than real time), the playhead has moved toward `delay`, so a replacement joining at `maxDelay` first downloads and decodes already-played frames that `#late` drops while competing with the outgoing subscription. Joining at `delay` instead is worse on a continuous stream because the switch waits `lookahead` for the playhead to reach the replacement.

Implementation guidance:

- Give a replacement `Rendition` in `js/watch/src/video/decoder.ts` (one constructed with a `predecessor`) a fixed join lag `min` equal to the newest media timestamp the predecessor received minus `sync.now()`, clamped to `[sync.out.delay, sync.out.maxDelay]` and held fixed for the lifetime of that subscription (changing `min` re-resolves the join in `subscribeMedia`, `js/watch/src/media.ts:17`).
- Keep `max` following `sync.out.maxDelay` as before, and keep cold joins (no `predecessor`, or no playhead / received timestamp yet) joining at `maxDelay`.
- Add a unit test in `js/watch` with a burst reply on an in-process track and a rendition switch after the playhead has passed part of the burst, asserting the replacement's first decoded frame is at or past the playhead.

Public API: none. Wire: none.

## Closes

- [#11359](https://github.com/moq-dev/moq/issues/11359)
