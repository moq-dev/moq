# [S] Excuse initial buffered-range startup seek in moq-hls player::long_gops

## Goal

Resolve the `live raised` startup-gap race in `moq-hls`'s `player::long_gops`
test so `just test hls-player` passes reliably under `taskset` contention
without weakening mid-playback jump detection or changing live HLS playlist
output.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-12/README.md) (no raised
timeouts or retries, never load host CPU to reproduce, and reproduce before
fixing).

Settled direction (Maintainer pick: Option A, harness):

- Teach `test/video/src/hls.ts` to recognize and excuse `hls.js`'s initial
  startup seek from `mediaTime === 0` into the first `video.buffered` range
  (matching [#14861](https://github.com/moq-dev/moq/pull/14861)'s pre-seek
  frame-0 race guard) strictly for live pages (for example via an explicit
  `play()` option set only on live pages such as `live raised` in
  `test/video/long-gops.browser.ts`). Recorded and `?start=` range pages must
  continue to report any undeclared startup skip, preserving the `#14861` /
  `#14525` / `#14406` missing-`#EXT-X-START` regression coverage (such as
  `recorded_ladders` at `test/video/ladders.browser.ts:30`), which previously
  rejected matching an undeclared initial buffered audio boundary globally;
  Option A narrows that rule for live pages only while keeping `#14861`'s
  declared `EXT-X-START` rule separate and preserving all post-seek and
  mid-playback jump detection.
- Rejected Option B: changing live `rs/moq-hls` playlists or master generation
  (`rs/moq-hls/src/server/routes.rs:270-306`) to couple rendition start
  boundaries, omit uncovered leading video, or emit live `#EXT-X-START`.

Evidence and code references:

- `test/video/src/hls.ts:53-69,130-137`
  ([#14861](https://github.com/moq-dev/moq/pull/14861), commit `1b5aa47d3e`):
  captures `startOffset` from `MANIFEST_LOADED` (`EXT-X-START`), records the
  first `seeking` event into `startSeek` only when `startOffset !== null` and
  within tolerance, and excuses `previous?.mediaTime === 0` only when
  `startSeek !== undefined`.
- `test/video/long-gops.browser.ts:24-33`: runs `live raised`
  (`/raised/master.m3u8`, `startLevel: 1`) concurrently with seven other pages
  and asserts `assert.deepEqual(jumps, [], name)`.
- `rs/moq-hls/tests/integration/player.rs:480-575`: `long_gops` publishes
  `raised` with 3 s GOPs (`publish_with_interval(..., Duration::from_secs(3))`).
  Its audio starts ~1.32 s after its video because each kind's first segment
  opens on the group covering the 3 s grid line, so `hls.js` seeks to
  ~`1.372666` (inside the first buffered range `[1.322667, 3]`). Passing runs
  present `1.366667` first; contended runs sometimes present frame 0 at
  `mediaTime === 0` before the seek lands, recording `jumps = [[0, 1.366667]]`.
- `rs/moq-hls/src/server/routes.rs:270-306`: `master_of` computes `start_info`
  and emits `#EXT-X-START` only for recorded/VOD queries (`recorded.is_some()`),
  not live playlists (keep unchanged per Option A).

Steps:

1. Reproduce `player::long_gops` under `taskset -c 0-3` (never loading host
   CPU) and confirm the `live raised` startup `jumps [[0, 1.366667]]` trace.
2. Update `test/video/src/hls.ts` so a pre-seek frame presented at
   `mediaTime === 0` before the initial startup seek lands is excused only when
   opted in for a live page (e.g. an explicit `play()` option set for
   `live raised` in `test/video/long-gops.browser.ts`), its timestamp precedes
   the initial `video.buffered` start, and the initial seek / next presented
   frame lands inside that same first buffered range. Keep `#14861`'s
   `EXT-X-START` handling separate, keep recorded and `?start=` pages rejecting
   any undeclared startup skip, and keep detecting any post-seek or
   mid-playback jump (`> 1 s`).
3. Verify with `just test hls-player` (confirming `recorded_ladders` and all
   `player::` browser tests pass with `#EXT-X-START` coverage intact) and
   repeated `player::long_gops` runs under `taskset -c 0-3`.

Public API: none. Wire: none.

## Closes

- [#14887](https://github.com/moq-dev/moq/issues/14887)
