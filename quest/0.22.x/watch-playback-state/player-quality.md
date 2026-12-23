# [L] Expose player quality snapshot and share definitions with CI and interop

## Goal

Expose a demand-driven, plain serializable `player.out.quality` snapshot on `Player` (and mirror it on `<moq-watch>`'s `out.quality`) with one canonical definition per playback quality number, drive the built-in Stats tab from those same definitions, and update `@moq/watch` CI and browser interop tests to assert against those same definitions rather than re-implementing their own.

Non-goals: `player.echo`, failed-join events, native player quality definition parity, wire changes, or breaking existing `0.22` signals.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#12923](https://github.com/moq-dev/moq/issues/12923)):
- ✅ Limit child 3 to the `player.out.quality` snapshot (one definition per number) plus CI/interop tests using those same definitions, deferring `player.echo`, failed-join events, and native player definition parity until needed (rejected: full scope with `player.echo`/failed-join/native parity; shipping only combined `player.out.state` without quality; doing all three children all-at-once).
- ✅ Include a built-in `verdict` on `PlayerQuality` graded via `Hang.Health.viewer` over `Hang.Report.INTERVAL` (1 s), giving apps, the Stats tab, and CI one canonical health verdict alongside the canonical numbers without each caller re-wiring two-snapshot `Hang.Health.viewer` state (rejected: exposing canonical measurements only and leaving health grading to callers).

Verified state on `main` (`792f1317d2`):
- `js/watch/src/player.ts:354-358` exposes `player.feedback()` and tells callers to parse it with transport counters through `Hang.Echo.SnapshotSchema` and grade two consecutive snapshots with `Hang.Health.viewer` (`js/hang/src/health.ts:218`), leaving every consumer to assemble rates, buffer depth, A/V skew, startup latency, and health verdicts itself.
- `js/watch/src/ui/stats.ts:8-145` polls every 250 ms and computes its own bitrate, FPS, stalls, underruns, skips, late frames, and RTT from raw `video.out.stats`, `audio.out.stats`, `audio.out.stalled`, and `connection.probe`.
- `test/interop/clients/js/src/probe.ts:190-245`, `test/interop/clients/js/media.ts`, and `test/audio-quality/clients/js/src/probe.ts:80-120` each independently read raw decoder/sync/renderer signals (`audio.out.stalled`, `audio.out.timestamp`, `video.out.stats`, `sync.out.delay`, even `@internal` `renderer.painted`) and compute stall/playout/skew metrics with separate definitions.
- `js/clock/src/types.ts:44` (`Duration`) is strictly nonnegative, throws on `JSON.stringify`, and stores fields under symbols that `postMessage` drops, so plain numbers with explicit units (`*Ms`, `*Bps`) are required for signed A/V skew and worker compatibility (`/quest/m4/plan-watch-worker.md`).

Implementation guidance:
- **Single-definition `PlayerQuality` snapshot (`js/watch/src/quality.ts`, `js/watch/src/player.ts`, `js/watch/src/element.ts`)**:
  - Export `PlayerQuality` as plain JSON- and `postMessage`-serializable data with explicit units and one canonical definition per number:
    - **Timeline & startup**: `startupMs?: number` (elapsed monotonic ms from active watch start to first painted video frame or first audible audio, whichever is primary), `delayMs: number` (`sync.out.delay`), `avSkewMs?: number` (signed `videoTimestampMs - audioTimestampMs` while both are actively playing, undefined otherwise).
    - **Video** (when video rendition is selected/active): `rendition?: string`, `codec?: string`, `width?: number`, `height?: number`, `bitrateBps?: number` (interval receive rate), `fps?: number` (interval decoded/rendered rate), `bufferedMs: number` (contiguous buffer ahead of playhead), `frames`, `bytes`, `late`, `errors`, `stalls`, `stalledMs` (including any in-progress stall duration, matching `Tally.report` in `js/watch/src/feedback.ts:103-107`).
    - **Audio** (when audio rendition is selected/active): `rendition?: string`, `codec?: string`, `sampleRate?: number`, `channels?: number`, `bitrateBps?: number`, `bufferedMs: number`, `jitterMs?: number` (measured arrival jitter from `Audio.DecoderOutput.jitter`, excluding any catalog-advertised floor), `frames`, `bytes`, `late`, `errors`, `stalls`, `stalledMs`, `underruns`, `skips`, `trimmedMs`, `acceleratedMs`.
    - **Transport** (when connection is wired): `transport?: "webtransport" | "websocket"`, `rttMs?: number`, `estimatedRecvBps?: number`, `grantBps?: number` (`player.out.grant`).
    - **Verdict**: `verdict: Hang.Health.Verdict` (`"unknown" | "healthy" | "degraded" | "unhealthy"`) gated by `player.out.state`: `"unhealthy"` when `state.kind === "failed" || state.kind === "unsupported"`, `"unknown"` when `state.kind` is not `"playing"` or `"buffering"` (`idle`, `connecting`, `offline`, `loading`, `paused`), and otherwise graded directly through `Hang.Health.viewer` (`js/hang/src/health.ts:218`) over consecutive `Hang.Report.INTERVAL` (1 s) snapshots so `player.out.quality.verdict` matches echo-report grading and never reports `"healthy"` for a failed or non-playing player.
  - **Demand-driven observation**: expose `quality?: Getter<PlayerQuality>` on `PlayerOutput` and `<moq-watch>`'s `out` (optional on the `0.22` TypeScript type for `just api-diff --deny js`, always populated at runtime; made required in `0.23`). Run `Hang.Health.viewer` grading on the `Hang.Report.INTERVAL` (1 s) cadence (even if UI rate graphs refresh faster or at 1 s) and subscribe to `connection.probe` / `connection.sample` only while `quality` has at least one observer (same demand pattern as `js/watch/src/echo.ts:154-160`), so unobserved players incur zero timer or PROBE overhead.
  - **Unify built-in Stats tab (`js/watch/src/ui/stats.ts`)**: drive `statsTab` from `watch.out.quality` (removing its duplicate `rate()` / FPS / stall / underrun math) so the UI Stats tab, `player.out.quality`, and CI all show the exact same numbers.
- **Wire CI and interop tests to use `player.out.quality` definitions**:
  - Update `test/interop/clients/js/src/probe.ts` and `test/interop/clients/js/media.ts` to read `el.out.quality` for player-reported playback metrics (`delayMs`, `avSkewMs`, `stalls`, `stalledMs`, `underruns`, `late`, `errors`, `verdict`, `startupMs`, etc.), keeping the independent canvas pixel (`readCanvas`) and audio tone (`ToneCheck`) ground-truth oracles intact and cross-checking `out.quality` against them. Because `Hang.Health.viewer` grades 1 s windows (where a single transient late frame on a 30 fps stream can briefly grade `"degraded"`), avoid asserting an uninterrupted single-window `"healthy"` streak on noisy playback; assert sustained healthy behavior across windows and verify negative controls move counters and verdict out of `"healthy"`.
  - Add negative-control assertions in `test/interop/clients/js/media.ts` using faults that actually move the measured quality counters/verdict (such as an induced stall, late frames, or shifted media timestamps; not `--fault frozen-video` or `--fault audio-offset`, which preserve frame cadence and media timestamps in `test/interop/clients/js/src/fixture.ts:344-376`), proving a broken quality metric or verdict fails CI.
  - Where `test/audio-quality/clients/js/src/probe.ts` reads overlapping player metrics (`stalls`, `underruns`, `delay`), align its definitions with `player.out.quality` while keeping its quantum-level audio worklet tap and its catalog-advertised jitter field (`probe.ts:190`, `schema.ts:579`, distinct from measured arrival `jitterMs`) intact.
- **Verification**:
  - Deterministic manual-clock unit tests in `js/watch/src/` (`quality.test.ts`, `player.test.ts`): verify every field's exact definition (startup time, signed `avSkewMs`, in-progress `stalledMs`, interval `bitrateBps`/`fps`, `bufferedMs`, `Hang.Health.viewer` verdict transitions across healthy/degraded/unhealthy and counter resets, `"unknown"` while idle/paused/connecting/offline, and `"unhealthy"` on fatal decoder error or rejected catalog), `JSON.stringify` / `structuredClone` round-trip, and zero timer/PROBE activity when unobserved.
  - Run `just test interop --all` (or the JS browser interop suite) and verify negative controls fail on broken variants.
  - Update `js/watch/api/index.api.md` and `js/watch/api/element.api.md` via `just js fix` and verify `just api-diff --deny js` passes.

Public API: additive `PlayerQuality` type, `PlayerOutput.quality?: Getter<PlayerQuality>`, and `<moq-watch>` `out.quality?: Getter<PlayerQuality>` in `@moq/watch` / `@moq/watch/element`. Wire: none.

## Required

- [Expose combined player.out.state and drive @moq/watch/ui solely from it](/quest/0.22.x/watch-playback-state/player-state.md) - establishes `player.out.state` and the connection wiring on `Player`

## Related

- [Plan: where the watch worker lives and who spawns it](/quest/0.24/plan-watch-worker.md) - `player.out.quality` stays plain serializable data and demand-driven for worker transport
- [Make 0.22.x telemetry fields required](/quest/0.23/js-telemetry-fields-required.md) - `0.23` cleanup pattern for making additive optional output fields required

## Closes

- [#12923](https://github.com/moq-dev/moq/issues/12923)
