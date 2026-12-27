# [S] Diagnose and fix intermittent 1.4 s jump in HLS long_gops range test

## Goal

Instrument `test/video/src/hls.ts` with `presentedFrames`, callback wall-clock delta, and `seeking`/`seeked` evidence to distinguish `requestVideoFrameCallback` starvation under 7+ parallel Playwright pages from real media discontinuity or an hls.js initial hole-skip in `player::long_gops` (`range long`), then fix the confirmed cause without loosening the jump assertion.

Non-goals: raising the `mediaTime - last > 1` jump threshold; ignoring the first callback or suppressing `jumps`; removing `range long` coverage; changing public APIs or wire behavior.

## Plan

Imported 2026-12-27 from [#14406](https://github.com/moq-dev/moq/issues/14406) (observed on Linux arm64 running `just test hls-player` in `player::long_gops`: `range long` loaded `/long/master.m3u8?start=6` at level 1, loaded segments 3, 4, 6, 7, 9, 10, 12 in order, ended at 21 s matching duration with no HLS errors, yet failed `test/video/long-gops.browser.ts:32` with `jumps: [[0, 1.4]]`, while `range long alone` reported no jump and a subsequent run passed).

Decided 2026-12-27 (afk, /quest-afk): fold [#14406](https://github.com/moq-dev/moq/issues/14406) into `test-flakes-10` as one `[S]` quest that first instruments `test/video/src/hls.ts` to separate `requestVideoFrameCallback` starvation from real media discontinuity or an hls.js initial hole-skip before fixing the confirmed cause (rejected: widening the 1 s jump tolerance or serializing pages blindly without proof, which would mask a real initial hole seek such as the `1.4 s` hole seen in [#14429](https://github.com/moq-dev/moq/pull/14429)).

### Code context

- `test/video/long-gops.browser.ts:20-36`: runs 7 parallel Playwright pages via `Promise.all` (8 once [#14429](https://github.com/moq-dev/moq/pull/14429) adds `live raised`), including `range long` (`/long/master.m3u8?start=6`, `startLevel: 1`) and `range long alone`, and asserts `assert.deepEqual(jumps, [], name)` at `:32`.
- `test/video/src/hls.ts:45-53`: records `[last, mediaTime]` in `jumps` whenever consecutive `requestVideoFrameCallback` callbacks satisfy `mediaTime - last > 1`, without capturing `metadata.presentedFrames`, callback wall-clock delta (`now`), `video.readyState`, buffered ranges, or `seeking`/`seeked` events. Also shared by `test/video/ladders.browser.ts`.
- `rs/moq-hls/tests/integration/player.rs:439-445` (and `:446-505`): `long_gops` encodes 24 s live broadcasts (`long` with 3 s GOPs on a 2 s grid and `even` with 2 s GOPs; [#14429](https://github.com/moq-dev/moq/pull/14429) adds `raised` with a 3 s grid), seeds 14 s before spawning `bun run long-gops`, and feeds the remaining 10 s on host time.
- Related observation in [#14429](https://github.com/moq-dev/moq/pull/14429): during validation of PR [#14429](https://github.com/moq-dev/moq/pull/14429), `recorded_ladders` (`test/video/ladders.browser.ts`, sharing `test/video/src/hls.ts`) also hit a `1.4 s` initial hole seek by hls.js in its late high-rendition `added` scenario. Because both failures share the exact `1.4 s` magnitude at startup, instrumentation must check for an initial hole/media-start seek alongside callback starvation rather than assuming browser load alone.

### Approach

1. **Instrument `test/video/src/hls.ts` first**: extend the callback and video event tracing in `play()` to capture `presentedFrames`, `mediaTime`, callback wall-clock timestamp (`now`) and inter-callback delta, `video.readyState`, `seeking`/`seeked` events with `currentTime` and buffered ranges, and segment timestamps around any detected jump (keeping existing `play()` callers compatible).
2. **Reproduce and classify `jumps: [[0, 1.4]]`**: run `player::long_gops` (comparing `range long` against `range long alone`, inspecting segment requests and timestamps around initial segment 3 at `start=6` and the 5->6 slot gap, and checking whether the `1.4 s` jump matches [#14429](https://github.com/moq-dev/moq/pull/14429)'s initial hole seek). Classify using the recorded evidence:
   - **Real media discontinuity / hls.js initial hole seek** (`seeking`/`seeked` fires, buffered media starts after 0, or `presentedFrames` increases by ~1 across the `1.4 s` leap): fix the HLS range/playlist/segment start alignment in `rs/moq-hls` that introduces the hole, and add a deterministic test reproducing the hole before the fix.
   - **`requestVideoFrameCallback` starvation under 7+ parallel Playwright pages** (`presentedFrames` advances by ~42 frames at 30 fps and wall-clock delta matches ~1.4 s with no `seeking`/`seeked` and contiguous buffered media): fix the confirmed observer/scheduling cause so starved observer callbacks are not misreported as media jumps while genuine media skips still fail, backed by a deterministic callback-starvation test proving real media skips remain caught.
3. **Verify without loosening assertions**: keep the strict jump assertion for real media skips, run `quest gate just test hls-player` (covering `long_gops` and `ladders`), and run `just ci`.

Public API: none. Wire: none.

## Closes

- [#14406](https://github.com/moq-dev/moq/issues/14406)

## Related

- [PR #14429](https://github.com/moq-dev/moq/pull/14429) - adds a 3 s-interval broadcast to `long_gops` and observed a `1.4 s` initial hole seek in `recorded_ladders`
