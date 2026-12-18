# [M] js/watch playback replays finish within Bun's deadline and cannot leak their browser globals

## Goal

The `js/watch/src/playback.test.ts` replays finish well within Bun's default
5 s per-test deadline during a loaded full `just check`, keeping their
playback assertions. These include `the shared PROBE grant takes the picture
down and back up once per step` and the `goaway`, `drop` and `restart` cases
of `%s recovers on the same player`. When a replay fails, times out or is
cancelled, nothing it started outlives its test: the globals `browser()`
installs are restored and its pending work stops before the next test begins.

Non-goals: raising the deadline, weakening assertions, or retries.

## Plan

Imported 2026-12-17 from [#12112](https://github.com/moq-dev/moq/issues/12112).
During `just check` for [#12108](https://github.com/moq-dev/moq/pull/12108),
on base `6586235aef`, the PROBE case took 5.08 s and the goaway case 5.00 s.
Each publishes through its own `Legacy.Producer`. Bun moved on while the
goaway assertion still ran, so later tests saw `currentTime` near 2.97 s,
`AudioDecoder` as the fake `AudioCodec`, and a `document` in the worker test.
`browser()` in `js/watch/src/playback.test-util.ts` installs all three, and
its disposer waits for the asynchronous replay to unwind.

1. **Profile** both replays alone, pinned to one core with `taskset`, as
   [#9781](https://github.com/moq-dev/moq/pull/9781) did for the audio
   replays. Find where the time goes: the replay's own publisher, simulated
   clock steps, or per-frame work. Cut the cost at its cause, or shorten the
   simulated run to the least that still reaches the asserted states.
2. **Isolate teardown from the replay**: restore every global `browser()`
   installs synchronously in a scope the test owns, not after the replay's
   promise settles. Abort the replay's effects and timers through one
   controller the test owns, so a timed-out continuation finds its fakes gone
   and stops. Run the replays in a separate worker or process only if that
   still leaves pending work able to reach a later test.
3. **Verify**: a replay slowed past the deadline by an injected delay leaves
   no global or running work for the next test, and both replays pass a full
   `just js test` under load with time to spare. Record before and after
   timings.

Public API: none. Wire: none.

## Hosts

- linux - step 1 pins the replays to one core with `taskset`

## Closes

- [#12112](https://github.com/moq-dev/moq/issues/12112)
