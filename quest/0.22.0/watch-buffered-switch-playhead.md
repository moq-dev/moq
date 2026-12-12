# [S] Join buffered rendition switches at the playhead in @moq/watch

## Goal

When a buffered `<moq-watch>` (nonzero `lookahead`) switches video renditions within one identity, start the replacement rendition at the group containing the outgoing playhead instead of cold-joining at `delay + lookahead` behind the live edge, so ABR switches mid-burst avoid downloading and decoding already-played groups without skipping past the playhead or stalling the handoff.

## Plan

Found in review of [moq-dev/moq#11043](https://github.com/moq-dev/moq/pull/11043), which joins every buffered `Rendition` in `js/watch/src/video/decoder.ts:671` at `sync.out.maxDelay` (`delay + lookahead`) behind the live edge, oldest group first. On a continuous stream that lands at the playhead, because a buffered mid-stream join plays `maxDelay` behind. Mid-burst (such as a reply written faster than real time), the playhead has moved toward `delay`, so a replacement cold-joining at `maxDelay` first downloads and decodes already-played groups while competing with the outgoing subscription.

Do not implement `#11359`'s originally sketched live-edge lag (`newest_received - sync.now()`): `Container.subscription` resolves a live lag against the serving hop's live edge (`N_r`), which during a bandwidth-limited burst can be several groups ahead of the newest frame (`N_p`) the outgoing rendition has received. Joining at `N_r - (N_p - playhead)` would start ahead of the playhead by `N_r - N_p`, skipping media and stalling the handoff.

Implementation guidance:

- For a replacement `Rendition` in `js/watch/src/video/decoder.ts` (one with an active `predecessor` and a known playhead `sync.now()` on a timed track), anchor the replacement subscription using an absolute playhead time start (`Range.start` at the playhead's media timestamp, converted to the track's timescale) where supported, so the serving hop resolves the containing group (decoding from that group's keyframe) directly without depending on how far ahead `N_r` sits. Keep the existing live-edge `maxDelay` join for cold joins, untimed tracks, or when no playhead exists yet so playback never skips past the playhead.
- Follow `js/hang/src/container/consumer.ts` and `js/watch/src/media.ts` boundary/update rules: `Container.subscription` preserves explicit time starts and `Container.update` retunes `max` without re-resolving an already-placed live join; verify how a time-anchored replacement interacts with `maxDelay` expiry and `subscribeMedia` updates.
- Add a unit test in `js/watch` with a burst reply on an in-process track where the serving hop holds groups ahead of what the outgoing rendition has read, switching after the playhead passes part of the burst, and asserting both the first requested group (containing the playhead) and a smooth handoff whose first rendered frame is at or past the playhead without losing media.

Public API: none. Wire: none.

## Closes

- [#11359](https://github.com/moq-dev/moq/issues/11359)
