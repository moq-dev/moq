# [S] Cut CPU cost of js/watch playback.test.ts replays

## Goal

`recorded bufferbloat freezes once, drains and returns to lip sync` and the
other simulated replays in `js/watch/src/playback.test.ts` take a fraction of
their current ~1.8 s single-core CPU so a busy host never hits bun's 5 s
timeout, while verifying the exact same player behavior and assertions.

Non-goals: raising bun's test timeout, adding retries, or loosening any
assertion (`video_freezes_total`, `video_freeze_ms_max`,
`video_recover_ms_max`, `steady`, `continuous`, `neverFrozenSilently`).

## Plan

Imported 2026-12-22 from
[#13271](https://github.com/moq-dev/moq/issues/13271) (culprit
[moq-dev/moq#11943](https://github.com/moq-dev/moq/pull/11943)).

### Verified hotspots on `main`

- **`recorded bufferbloat freezes once, drains and returns to lip sync`**
  (`js/watch/src/playback.test.ts:949-977`) replays 9 s of arrivals sliced from
  `test/audio-quality/traces/relay-mic-stall.json` (`recording()` at
  `playback.test.ts:928-938`: `15_000 - 2 * GOP` to `22_000`) through
  `replay()` (`playback.test.ts:446-717`) and takes ~1.8 s of single-core CPU
  (failing at 5,066 ms under a 3x host slowdown).
- **Per-packet 20 ms audio grouping instead of normal 100 ms `JOIN`**:
  - In `replay()` (`js/watch/src/playback.test.ts:601-605`), `publish(...)`
    passes `join: fault || schedule.length ? JOIN : undefined`.
  - In `publish()` (`playback.test.ts:103-112`), `!join` forces a new group on
    every 20 ms audio packet (`PACKET = 20` at
    `js/watch/src/playback.test-util.ts:8`) instead of the publisher's normal
    `JOIN = Duration.millis(100)` (`js/hang/src/container/track.ts:29`).
  - Because `recorded bufferbloat`, `tail drop`, `animationHold`,
    `video-only stall`, and all 19 Bluetooth tests pass neither `fault` nor
    `schedule`, they pay 5x MoQ audio group and stream turnover across 7-10 s
    replays.
- **Shared per-tick replay overhead**:
  - `periodic(QUANTUM_MS, ...)` (`playback.test.ts:640-645`) arms a manual
    clock timer and calls `device.quantum()` (`playback.test-util.ts:302-311`)
    375 times per simulated second (`QUANTUM_MS = 128 * 1000 / 48_000` ms at
    `playback.test-util.ts:10`), running `render.process`, constructing
    `MessageEvent`s, and scanning every 128-sample buffer with
    `findIndex`/`findLastIndex` (`record()` at `playback.test.ts:762-768`),
    including during idle lead-in before playback starts (`playback.test.ts:596-606`)
    and while muted.
  - `periodic(REFRESH, paint)` (`playback.test.ts:568-585`, 60 ticks/s)
    polls `indicators.peek()` and allocates a `Display` snapshot every frame.

### Approach

1. **Profile first on one core**: measure baseline single-core CPU with
   `taskset` on `recorded bufferbloat freezes once, drains and returns to lip sync`
   and the full `js/watch/src/playback.test.ts` file, and profile where the
   ~1.8 s goes so edits target the real hotspots.
2. **Use normal 100 ms `JOIN` audio grouping by default in `replay()`**:
   - Pass `join: JOIN` in `replay()` (`js/watch/src/playback.test.ts:601-605`)
     so long replays model normal 100 ms audio groups rather than 20 ms
     per-packet groups.
   - If per-packet audio grouping is deliberate coverage for a specific
     behavior, keep it in one short test (e.g. a 1-GOP test) rather than on
     long replays.
3. **Cut shared replay loop work without changing player behavior**:
   - Reduce unnecessary timer/worklet/driver churn (such as 375/s audio quantum
     timer arms during idle lead-in or muted stretches, batching or
     streamlining `FakeWorklet` / `periodic` overhead in `playback.test.ts` and
     `playback.test-util.ts`) while keeping the real `Render` processor,
     playout clock, and lip-sync checks intact.
   - Check whether the ~1.8 s also reflects avoidable hot-path overhead in
     `js/watch` or `js/net` itself; fix any real production hotspot found,
     otherwise keep changes in the test harness.

### Verification

- Record before/after single-core CPU measurements using `taskset` for
  `recorded bufferbloat freezes once, drains and returns to lip sync` and for
  the full `js/watch/src/playback.test.ts` suite, confirming large headroom
  well below bun's 5 s timeout even under 3x+ contention.
- Confirm the optimized test still fails against a deliberately broken player
  (e.g. injecting an extra freeze or lip-sync skew and seeing the test fail).
- Run `just check` / `bun test js/watch/src/playback.test.ts`.

Public API: none. Wire: none.

## Closes

- [#13271](https://github.com/moq-dev/moq/issues/13271)

## Related

- [moq-dev/moq#11943](https://github.com/moq-dev/moq/pull/11943) - merged PR that added `js/watch/src/playback.test.ts`
