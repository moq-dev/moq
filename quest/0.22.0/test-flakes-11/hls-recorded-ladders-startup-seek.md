# [S] Distinguish hls.js startup seek from playback jumps in recorded_ladders

## Goal

Distinguish `hls.js`'s expected startup seek to a declared `#EXT-X-START` offset from real playback jumps in `test/video/src/hls.ts`, without masking missing `#EXT-X-START` regressions or post-start discontinuities, so `player::recorded_ladders` passes reliably on Linux arm64.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-11/README.md).

Decided 2026-12-28 (triage): ✅ exclude only an initial startup seek matching a declared `#EXT-X-START` offset in the loaded playlist before playback advances (rejected: blindly skipping all jumps before the first `seeked` event, or matching an undeclared initial buffered audio boundary, either of which would regress [moq-dev/moq#14525](https://github.com/moq-dev/moq/pull/14525) / [moq-dev/moq#14406](https://github.com/moq-dev/moq/issues/14406) missing-`#EXT-X-START` coverage).

Evidence:

- `test/video/src/hls.ts:103-125`: `requestVideoFrameCallback` is registered before `hls.attachMedia(video)` (added in `658000e423` / [moq-dev/moq#14525](https://github.com/moq-dev/moq/pull/14525) so startup jumps stay observable), unconditionally pushing `mediaTime - previous.mediaTime > 1` into `jumps`.
- `test/video/ladders.browser.ts:28`: `assert.deepEqual(jumps, [], at)` fails on `[[0, 1.3]]` for `added from 0 {"startLevel":0}` on Linux arm64 when Chrome presents the frame at `t = 0` before `hls.js` completes its startup seek to `1.322667` (first buffered audio).
- `rs/moq-hls/tests/integration/player.rs:388-450`: `recorded_ladders` fixture (`added` archive at lines 412-435).

Steps:

1. Reproduce `player::recorded_ladders` (`just test hls-player`) on Linux arm64 and inspect the `seeks`, `playlists`, `audioPlaylists`, and `jumpFrames` report for `added from 0 {"startLevel":0}` to verify the declared `#EXT-X-START` offset (`startTimeOffset`) and startup seek timing.
2. Update `test/video/src/hls.ts` so an initial startup transition from `t = 0` before playback has advanced is excluded from `jumps` only when it matches an `#EXT-X-START` offset actually declared in the loaded playlist, while still recording unexpected startup jumps (such as a missing `#EXT-X-START` where `hls.js` skips to buffered audio on its own) and all post-start discontinuities.
3. Verify `just test hls-player` passes repeatedly on Linux arm64 and that `#14406`-style regressions (missing `#EXT-X-START` or post-start jumps) still fail the jump assertion.

Public API: none. Wire: none.

## Related

- [#14781](https://github.com/moq-dev/moq/issues/14781) (distinct deterministic HLS start offset mismatch in `long_gops` on Linux arm64)

## Closes

- [#14822](https://github.com/moq-dev/moq/issues/14822)
