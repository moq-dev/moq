# [S] Fix live even bufferStalledError in moq-hls player::long_gops

## Goal

Reproduce and diagnose why `player::long_gops`'s `live even` player hits `bufferStalledError` with only `[2, 2.496]` buffered on Linux arm64, and fix the root cause (whether in `moq-hls` live segment/playlist generation or in `long_gops`'s wall-clock feeding / 8-page concurrency) without weakening the error assertion or adding retries.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-11/README.md) (no raised timeouts or retries, never load host CPU to reproduce, and reproduce before fixing).

Evidence:

- Reported on Linux arm64 (1 failure in 10 local runs on a busy host): `live even` failed with `bufferStalledError@2.4 Playback stalling at @2.445141 due to low buffer ({"len":0.050859,"start":2,"end":2.496,"buffered":[{"start":2,"end":2.496}],"bufferedIndex":0})`, while `jumps` was empty and playback reached the end.
- `rs/moq-hls/tests/integration/player.rs:480-585`: `long_gops` runs under `kio::clock::host_time()`, seeds `SEED = 14 s`, serves classic HLS via `ladders.source.server()`, notifies `connected` on the first `GET /`, and feeds `14 s..24 s` at 250 ms real-time `kio::clock::sleep_until` intervals.
- `test/video/long-gops.browser.ts:20-45`: launches 8 concurrent Chromium pages via `Promise.all` (`live even` is first) and enforces `allowed = name.includes("long") ? ["fragGap"] : []` (never relax this to allow `bufferStalledError`).
- `test/video/src/hls.ts:51-54`: records `Hls.Events.ERROR` entries into `errors`.

Steps:

1. Reproduce `player::long_gops` (`just test hls-player`) on Linux arm64 (slowing only the test process, e.g., pinning with `taskset` or adding targeted instrumentation, never loading host CPU) and capture the full `play()` JSON report (`playlists`, `audioPlaylists`, `loaded`, `seeks`) for `live even`.
2. Distinguish a real `moq-hls` live playlist, segment, or MSE-append defect (checking recent HLS fixes such as [#14725](https://github.com/moq-dev/moq/pull/14725) and [#14859](https://github.com/moq-dev/moq/pull/14859)) from the `long_gops` harness starting its host-time feed on the first `GET /` while 8 Chromium pages open and initialize concurrently (leaving `live even` with a narrow `[2, 2.496]` initial buffer).
3. Fix the verified root cause in `rs/moq-hls` or the `long_gops` fixture without relaxing `allowed` in `test/video/long-gops.browser.ts`, raising timeouts, or adding retries.
4. Verify `just test hls-player` passes reliably across repeated runs on Linux arm64.

Public API: none. Wire: none.

## Related

- [hlsjs-ll-final-segment-freeze.md](/quest/parked/hlsjs-ll-final-segment-freeze.md) (distinct upstream `hls.js` LL-HLS `EXT-X-ENDLIST` final-segment freeze)

## Closes

- [#14865](https://github.com/moq-dev/moq/issues/14865)
