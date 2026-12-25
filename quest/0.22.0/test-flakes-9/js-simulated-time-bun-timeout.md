# [S] Prevent Bun 5 s timeouts from failing simulated-time JS tests and leaking state

## Goal

Simulated-time JS tests finish with a wide enough margin inside Bun's 5 s per-test timeout to pass a loaded `just check`, and one test failure or timeout cannot break subsequent tests.

Non-goals: raising or removing Bun's timeout; weakening test assertions; changing public APIs or wire behavior.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13547](https://github.com/moq-dev/moq/issues/13547), [moq-dev/moq#10463](https://github.com/moq-dev/moq/issues/10463), and [moq-dev/moq#13753](https://github.com/moq-dev/moq/issues/13753).

### Code context

- `#13547`'s initial diagnosis was incorrect: `js/watch/src/archive.test.ts:82-84` already installs `using clock = manual()` and `using device = browser(undefined)` and closes resources in `try`/`finally` (lines `170-179`).
- The actual root cause matches `#10463`: Bun's default 5 s per-test timeout fires under host load on simulated-time tests that take ~0.3-1.4 s alone. When Bun times out an `async` test before its body unwinds, `using` disposers and `finally` blocks have not executed yet, leaving the timed-out test's `Manual` clock, mocked browser globals, and async loops running into subsequent tests in the same file.
- There is no root `bunfig.toml` yet; each JS package defines its own `bunfig.toml` (e.g., `js/watch/bunfig.toml`, `js/net/bunfig.toml`) preloading `../clock/src/preload.ts` and `../net/src/cache.test-util.ts`, and `sh/js/workspace.py` invokes `bun run test` (`bun test --only-failures`) inside each package directory.
- `#10463`'s latest report lists seven tests hitting the 5 s limit under load alongside `js/watch/src/archive.test.ts` and `fit`:
  - `@moq/net`: `"a subscription ended over the session's cap resumes on the same route"`, `"a subscription ended before it delivered anything ends the track instead of looping"`, and `"a recovery over the session's cap ends its copy, whose readers resume"` (0.8-1.4 s alone)
  - `@moq/watch`: `"exposes the measured arrival jitter while decoding"`, two `"Decoder across a rename or a pause"` tests (0.3-1.0 s alone), and `"replay at auto > sizes the target from the arrival spread, not a round trip"` (0.65 s alone)
- `#13753` adds `js/net/src/lite/drop_burst.test.ts` `"a window of more expired groups than the track records drains in a few recoveries"` (added in [PR #13726](https://github.com/moq-dev/moq/pull/13726)):
  - Under `just ci`, `expect(drained).toBe(true)` failed with `false` (`drop_burst.test.ts:147-148`) on the fixed example `{ groups: 2809n, writes: [], lag: 2, held: 1n }` (779 ms). Because the failed assertion skipped `burst.close()` (`:156`), the burst kept emitting into `js/net/src/lite/drop_record.test.ts:333`, failing `expect(wire.heard).toEqual([])` with ~14,000 lines of recovery skips and drops for groups up to 2808.
  - Run alone five times, one run hit Bun's 5 s timeout (5,287 ms).

### Approach

1. **Guarantee teardown and isolation even on failure or timeout**:
   - Ensure test harnesses (`manual()` / `js/clock/src/preload.ts`, `browser()` in `js/watch/src/playback.test-util.ts`, `rewind()` in `js/watch/src/archive.test.ts`, and every `DropBurst` created in `js/net/src/lite/drop_burst.test.ts`) clean up installed clocks, mocked globals, active loops, and bursts via `afterEach` (and cancel/stop still-running loops) so a failing or timed-out test cannot corrupt subsequent tests (such as `js/net/src/lite/drop_record.test.ts:333`). Bun runs `afterEach` after a failure or timeout even though the test's own trailing `close()` or `finally` never ran.
2. **Await reader drain in `drop_burst.test.ts` (and verify no `#13726` product bug)**:
   - In `js/net/src/lite/drop_burst.test.ts:147-148`, await the reader's drain promise directly instead of asserting `drained` after fixed `settle` turns once `answered` resolves.
   - If awaiting reader drain hangs (never resolves on `{ groups: 2809n, writes: [], lag: 2, held: 1n }` or any generated case), treat that as a product bug introduced by [PR #13726](https://github.com/moq-dev/moq/pull/13726) and fix the underlying `js/net` recovery/drain bug rather than working around it in the test.
3. **Cut CPU cost of the slowest simulated-time tests**:
   - Profile and reduce unnecessary simulated steps or setup work in `js/watch/src/archive.test.ts`, the seven `@moq/net` / `@moq/watch` tests from `#10463`, and the 2,200- and 2,809-group fixed examples (and fast-check runs) in `js/net/src/lite/drop_burst.test.ts:159-163` without reducing behavioral coverage (still exceeding the track's skip-record capacity).
   - Record each test's before/after time on its own.
4. **Verify**:
   - Verify that a forced failure/timeout in one test (including `drop_burst.test.ts` before `drop_record.test.ts`) does not break the next test in the same file or run, and run `just js test`.
5. **Escalation fallback only if needed**: the [epic](/quest/0.22.0/test-flakes-9/README.md) never raises a timeout. If a profiled test still cannot finish with a wide margin inside 5 s, stop and ask the maintainer in PR `## Waiting` with the measured times whether Bun's default should become a hang guard like nextest's 60 s kill.

Public API: none. Wire: none.

## Closes

- [#13547](https://github.com/moq-dev/moq/issues/13547)
- [#10463](https://github.com/moq-dev/moq/issues/10463)
- [#13753](https://github.com/moq-dev/moq/issues/13753)
