# [S] Eliminate excessive per-quantum CPU overhead in js/watch delayed-audio tests

## Goal

Profile and eliminate the excessive per-quantum CPU and async overhead in
`js/watch/src/delayed-audio.test.ts` (or in `js/watch` hot paths if the profile
shows production slowness) so every test finishes well under Bun's 5 s limit
without raising timeouts, adding retries, or weakening timing, media-ordering,
or continuity assertions.

## Plan

Observed in local `just js fast watch` and `just ci` on Linux `x86_64` (not a
release check or Nightly batch), so routed to `0.22.0/test-flakes-16` per
[quest/README.md](/quest/README.md).

Active failure ([#15204](https://github.com/moq-dev/moq/issues/15204)): running
`quest gate bun test src/delayed-audio.test.ts` from `js/watch` on a busy host
exceeded Bun's 5,000 ms per-test deadline on the audio-only switch (`5,025 ms`)
and both `±300 ms` cases (`5,016 ms`, `5,017 ms`), with the live audio/video
switch taking `4,852 ms` and other runs hitting the `100 ms` link case. No
assertion failed before the deadlines.

Verified code pointers:

- `js/watch/src/delayed-audio.test.ts:169-189`: `live().play(duration)` steps
  the manual clock once per 128-sample audio quantum (`QUANTUM_MS ≈ 2.667 ms`,
  375 ticks/s), calling `write(at)`, `device.quantum()`, `device.refresh()`,
  and `await advance(Duration.millis(QUANTUM_MS))` on every tick.
- `js/watch/src/delayed-audio.test.ts:246-309`: multi-switch scenarios simulate
  20–30+ s of playback (~7,500–11,250 async quantum ticks each).
- `js/watch/src/playback.test-util.ts:302-324`: `refresh()` and `quantum()`
  dispatch worklet messages and flush canvas callbacks per tick.
- `js/net/src/fixture.test-util.ts:10-37`: `fixture()` wraps every `advance()`
  call in `track()` and `during()` (`Promise.allSettled`).

Steps:

1. **Profile first (without loading the host CPU)**: profile
   `js/watch/src/delayed-audio.test.ts` on `main` to separate time spent in
   production `js/watch` hot paths (`Signal` / `Sync` / audio playback),
   manual-clock `advance()` and `fixture()` `track()`/`during()` async
   overhead, and per-tick test work (`device.quantum()`, `device.refresh()`,
   `Sample` collection).
2. **Fix the measured bottleneck at its cause**:
   - If the profile reveals slowness in production `js/watch` `Signal`/`Sync`
     or audio hot paths, optimize the production code first.
   - Otherwise cut the excessive per-quantum test/fixture overhead while
     keeping per-quantum silence and level checks intact (do not skip
     `device.quantum()` steps in a way that hides silence or level glitches)
     and preserving all `steady()`, `forward()`, `silent()`, and delay
     assertions.
   - Never raise Bun's 5 s timeout, add retries, or reproduce by loading host
     CPU.
3. **Verify**: run `bun test src/delayed-audio.test.ts` from `js/watch`,
   `just js fast watch`, and `just check origin/main`, confirming every test
   finishes well under 5 s with before/after timings in `## Validation`.

Public API: none. Wire: none.

## Closes

- [#15204](https://github.com/moq-dev/moq/issues/15204)
