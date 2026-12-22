# [S] Stop rendition switches from stepping the picture back

## Goal

In `@moq/watch`, a rendition switch within one broadcast identity never paints
a picture older than the one on screen. Every switch promoted today still
completes, including with a fixed or `"instant"` delay.

Republishes, seeks, and a later group after a declared end are exempt: their
timeline starts over.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ keep the 100 ms promotion
bar and don't paint the older pictures (rejected: a zero slack, which could
leave a late rendition never promoted).

`caughtUp()` (`js/watch/src/video/playhead.ts:57`) promotes the incoming
rendition once it is within `SLACK` of the outgoing one, and everything it then
renders is painted. On `av-wifi`, 92 of 94 switches stepped back 33 to 100 ms
and then released the overlap in a burst.

- Leave the promotion decision alone. After it, hold the current picture until
  the new rendition has one at least as new.
- `js/watch/src/video/decoder.ts` paints through two paths: `#publish`, called
  from `onFrame` and with the handoff frame at promotion (line 525), and
  `out.frame`, set in `#runActive`. Apply one rule to both, and keep
  `out.timestamp` with the picture shown.
- Compare against `#picture`, whose `stream` (path, identity, origin) already
  tells a continuing timeline from a republish or seek. A restart after a
  declared end keeps the same `stream`, so `#onBreak` must clear the comparison.
- Update `#picture` in `#publish` as well: `#runActive` sets it later, so a
  promotion already queued would compare against an older picture.
- A rendition that ends before it passes the current picture must still
  complete the switch and report its end.
- Correct the `SLACK` comment, which calls it the largest visible step back.

Test in `decoder.test.ts` with auto, fixed, and `"instant"` delays, a late
rendition that trails for good within `SLACK`, one that ends early, a picture
published just before a queued promotion, a republish, a seek backwards, and a
declared end followed by lower timestamps.

Measure with `just test audio-quality --profiles av-wifi --runtimes chromium`.
Expect no negative media step at a height change and fewer `video_bursts` near
switches.

Public API: none. Wire: none.

## Closes

- [#12874](https://github.com/moq-dev/moq/issues/12874)
