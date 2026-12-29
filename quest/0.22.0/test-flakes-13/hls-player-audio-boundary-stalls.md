# [S] Fix audio segment boundary bufferStalledError in hls-player

## Goal

Reproduce under bounded per-process contention (never loading the host CPU) and
fix the root cause of `bufferStalledError` at audio segment boundaries in
`player::recorded_ladders` (`healthy from 0 {"startLevel":0}`) and
`player::long_gops` (`live even`) without relaxing
`assert.deepEqual(errors, [], at)`, broadening `allowed`, raising timeouts, or
adding retries.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-13/README.md) (no raised
timeouts or retries, never load host CPU to reproduce, and reproduce before
fixing).

Provenance: [#14980](https://github.com/moq-dev/moq/issues/14980) found these
flakes on a local busy-host run of `just test hls-player` on unmodified `main`
(while validating `#14975`); Nightly passes `hls-player` on its quieter runner,
so per [quest/README.md](/quest/README.md) they track in `0.22.0/test-flakes-13`
rather than `quest/0/`.

Sites and evidence from [#14980](https://github.com/moq-dev/moq/issues/14980):

- `test/video/ladders.browser.ts:16-36`: launches 13 concurrent Chromium tabs
  via `Promise.all` and asserts `assert.deepEqual(errors, [], at)` at line 35
  for `healthy` (failed on `healthy from 0 {"startLevel":0}` on unmodified
  `main`).
- `test/video/long-gops.browser.ts:19-43`: launches 8 concurrent Chromium tabs
  via `Promise.all` (`live even` first) and enforces
  `allowed = name.includes("long") ? ["fragGap"] : []` at lines 39-43 (failed
  intermittently on `live even`).
- `test/video/src/hls.ts:71-74`: shared `play()` helper recording every
  `Hls.Events.ERROR` entry into `errors` alongside `playlists`,
  `audioPlaylists`, `loaded`, and `seeks`.
- `rs/moq-hls/tests/integration/player.rs:389-595`: Rust fixtures
  `recorded_ladders` (`389-451`) and `long_gops` (`480-582`).
- `recorded_ladders` plays finished recorded VOD archives rather than a
  real-time host-clock feed, so an audio-boundary stall there cannot be
  attributed to live feeding cadence alone. Precedent
  [#14865](https://github.com/moq-dev/moq/issues/14865) ->
  [#14884](https://github.com/moq-dev/moq/pull/14884) (`1c81644e46`) proved an
  apparently "busy host" `hls-player` `bufferStalledError` was a real `moq-hls`
  server defect.

Steps:

1. Reproduce `player::recorded_ladders` and `player::long_gops`
   (`just test hls-player`) by pinning or slowing only the code under test
   (e.g., `taskset` CPU pinning or controlled per-request delay, never loading
   host CPUs), and capture the full `play()` JSON traces (`playlists`,
   `audioPlaylists`, `loaded`, `seeks`, `errors`) plus server/request timing
   around the stalling audio segment boundaries.
2. Distinguish a `moq-hls` server, playlist, or audio segment delivery defect
   from self-inflicted 13-tab / 8-tab Chromium contention starving audio
   segment fetches or MSE appends in `ladders.browser.ts` and
   `long-gops.browser.ts`.
3. Fix the verified root cause without relaxing
   `assert.deepEqual(errors, [], at)` in `test/video/ladders.browser.ts:35` or
   `allowed` in `test/video/long-gops.browser.ts:39-43`, raising timeouts, or
   adding retries.
4. Verify the diagnosed cause no longer fires under the reproducing setup, and
   verify `just test hls-player` passes reliably across repeated unpinned and
   4-CPU-pinned runs (matching `#14980`'s 4-CPU budget without starving
   real-time software decoding).

Shared issue handoff: [#14980](https://github.com/moq-dev/moq/issues/14980) is
shared with
[hls-ll-part-stats-accounting.md](/quest/0.22.0/test-flakes-13/hls-ll-part-stats-accounting.md).
If this quest finishes before `hls-ll-part-stats-accounting.md`, transfer
`## Closes` for `#14980` to
[hls-ll-part-stats-accounting.md](/quest/0.22.0/test-flakes-13/hls-ll-part-stats-accounting.md)
(and omit `Closes #14980` from this quest's PR) instead of closing `#14980`
early.

Public API: none. Wire: none.

## Closes

- [#14980](https://github.com/moq-dev/moq/issues/14980)

## Related

- [hls-ll-part-stats-accounting.md](/quest/0.22.0/test-flakes-13/hls-ll-part-stats-accounting.md) - sibling quest covering the `player::low_latency` `part.stats.total` accounting bug from `#14980`
