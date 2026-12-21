# [M] Add nightly Chrome LL-HLS playback test with hls.js

## Goal

Add an independent nightly headless-Chrome browser test exercising `moq-hls` LL-HLS playback under `hls.js` defaults (`lowLatencyMode` enabled, unshaped HTTP link, no forced `startLevel`, `startPosition`, or `liveSyncDurationCount`), verifying live byte-range part playback, `_HLS_part` blocking playlist reloads, stall-free continuity, and lower observed live latency than classic HLS hold-back.

Non-goal: altering the existing shaped-link ABR/resize fixture (`rs/moq-hls/tests/integration/player.rs`'s `player::playback` and `test/video/hls.browser.ts`), which intentionally pins `startLevel: 1`, `startPosition: 4`, and `liveSyncDurationCount: 5` on a 1 Mbit/s bottleneck to verify rendition switching, resize, and long GOPs.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12750](https://github.com/moq-dev/moq/issues/12750)):

- ✅ Add a separate nightly Chrome/`hls.js` LL-HLS browser test under default `lowLatencyMode` on an unshaped link while leaving the existing shaped-link ABR/resize test intact (rejected: closing as manual-only validation; modifying the existing ABR/resize test in place, where `hls.js` 1.7.5 stalls near 5 s if starting on 500 ms parts under the artificial 2 Mbit/s -> 1 Mbit/s cap).

Context: `test/video/hls.browser.ts:23-26,89-104` and `rs/moq-hls/tests/integration/player.rs:13-98` verify live HLS playback over a 1 Mbit/s shaped link (`shape` middleware) with forced whole-segment startup (`startLevel: 1`, `startPosition: 4`, `liveSyncDurationCount: 5`). `test/justfile:327-329` runs `just test hls-player` as a nightly lane in `.github/workflows/suite-tests.yml:87-88` (called by `.github/workflows/nightly.yml:52-58`), currently filtered to `-E 'test(=player::playback)'`.

- **Rust live server fixture (`rs/moq-hls/tests/integration/player.rs`)**:
  - Keep `player::playback` and `test/video/hls.browser.ts` untouched.
  - Add a second `#[ignore = "runs ffmpeg and Chrome; just test hls-player runs it nightly"]` test (e.g. `player::ll_hls_playback`) that serves `server.router()` directly without the `shape` bottleneck middleware, seeds an initial complete segment so the player can start cleanly on the live edge, and feeds the remaining live transport stream in real time before finishing cleanly.
  - Record incoming media-playlist query parameters (or verify from the browser's network requests) so the test confirms `_HLS_msn` + `_HLS_part` blocking reload requests actually reached `moq-hls` and completed cleanly.
- **Browser harness (`test/video/ll-hls.browser.ts`, `test/video/package.json`)**:
  - Add a `"ll-hls": "bun ./ll-hls.browser.ts"` script in `test/video/package.json` launched by the new Rust test.
  - Instantiate `new Hls()` with defaults (`lowLatencyMode: true`, no `startLevel`, `startPosition`, or `liveSyncDurationCount` overrides) and play `/live/master.m3u8` in headless Chromium via Playwright.
  - Assert:
    1. **Live part playback**: playback starts cleanly on an available complete segment and transitions into consuming `EXT-X-PART` byte-range parts (`PART_LOADED` / partial fragments buffered and played).
    2. **`_HLS_part` blocking reloads**: playlist reloads issue `_HLS_msn` and `_HLS_part` directives and advance across live updates.
    3. **Stall-free continuity**: zero fatal `hls.js` errors, zero `BUFFER_STALLED_ERROR` / `FRAG_GAP`, no `<video>` `waiting` stalls after playback begins, and played media duration stays in step with wall time through stream end.
    4. **Lower observed latency than classic hold-back**: sample `hls.latency` (live edge minus `video.currentTime`) during steady-state live playback before publication ends and assert it stays strictly below classic HLS hold-back (`3 * targetDuration` / classic 3-segment live sync for the fixture's segment grid, or below a paired `lowLatencyMode: false` classic baseline on the same fixture).
- **Nightly wiring & docs (`test/justfile`, `test/README.md`)**:
  - Widen `test/justfile`'s `hls-player` filter from `-E 'test(=player::playback)'` to `-E 'test(/^player::/)'` so the existing nightly `Tests (test hls-player)` job in `.github/workflows/suite-tests.yml` runs both independent player tests in one build without adding runner overhead.
  - Update the `HLS playback` entry in `test/README.md` to cover both the shaped-link ABR/resize test and the unshaped LL-HLS test.
- **Verification**:
  - Run `just test hls-player` locally and verify both `player::playback` and the new LL-HLS test pass.
  - Verify negative controls during implementation: disabling `lowLatencyMode` (or serving without part tags) fails the `_HLS_part` and latency assertions, and an injected buffer stall fails the continuity check.

Public API: none. Wire: none.

## Required

- [Serve LL-HLS playlists with blocking reload](/quest/0.22.x/ll-hls/playlist.md) - provides LL-HLS part playlists and `_HLS_part` blocking reload

## Closes

- [#12750](https://github.com/moq-dev/moq/issues/12750)
