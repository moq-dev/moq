# [XS] Watch keeps an MSF text track's zero jitter

## Goal

`toHang` (`js/watch/src/msf.ts`) converts an MSF text track's `jitter: 0` to
hang `jitter: 0`, as it already does for video and audio, instead of dropping it
to `undefined`. Fractional jitter still rounds up and negative jitter is still
rejected.

## Plan

Decided (maintainer, 2026-12-01, [moq-dev/moq#10133](https://github.com/moq-dev/moq/pull/10133#issuecomment-7328564374)):
text matches video and audio. Bug fix in shipped code, so it ships in a patch.

- The text branch of `toHang` passes `track.jitter` through `delayMillis`, which
  maps `0` to absent because a zero delay means "not behind". Switch it to
  `jitterMillis`, which the video and audio branches use; rounding and
  negative-value rejection are otherwise identical, so nothing else changes.
  Text `delay` keeps `delayMillis`.
- Test: extend the existing `rounds a fractional MSF jitter up, keeps zero, and
  rejects a negative one` case in `js/watch/src/msf.test.ts` with a text track
  (`codec: "vtt"`) carrying `jitter: 0` and asserting `u53(0)`, plus a
  fractional text jitter rounding up. The zero assertion fails on `main`.

## Required

- [Watch exports toHang](/quest/m3/watch-export-to-hang.md) - lands first so the two PRs don't conflict in `msf.ts` and `msf.test.ts`

## Related

- [Watch re-exports Msf](/quest/m3/watch-reexport-msf.md) - the other follow-up from the same `toHang` review
