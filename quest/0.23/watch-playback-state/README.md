# [L] Watch playback state

## Goal

Give `@moq/watch` callers, the built-in `<moq-watch-ui>`, and CI/interop tests one clear, serializable view of playback state and playback quality in `0.23`: promote autoplay-blocked audio (`audio.out.blocked`), drive the UI solely from one combined `player.out.state` signal, and expose one-definition `player.out.quality` telemetry shared with CI and interop tests.

Non-goals: `player.echo`, failed-join events, native player quality definition parity, or wire changes.

## Plan

Shared constraints across this `0.23` epic (`phase = "breaking"`):

- **Direct `0.23` required fields (no `?` shims)**: decided 2026-12-22 (maintainer, 0.22 release audit), expose `Audio.DecoderOutput.blocked: Getter<boolean>`, `PlayerOutput.state: Getter<PlayerState>`, `PlayerOutput.quality: Getter<PlayerQuality>`, and `<moq-watch>`'s `out.state` / `out.quality` as required fields directly in `0.23` rather than shipping optional `?` shims during `0.22`. Keep existing signals (`broadcast.out.status`, `audio.out.stalled`, `video.out.stalled`, `player.feedback()`, etc.) intact unless explicitly retired.
- **Worker-ready plain data**: plan-watch-worker may move `Player` and its connection into a worker. Keep `player.out.state` and `player.out.quality` plain JSON- and `postMessage`-serializable values (no `Error` instances, DOM nodes, or `@moq/clock` `Duration` class instances, which throw on `JSON.stringify` and drop symbol fields across `postMessage`), and keep quality sampling demand-driven so unobserved players pay zero timer or PROBE cost.
- **Downstream consumers**: `moq.pro`, `hang.live`, `moq.dev`, `studio`, `obs`, and `kixel.ai` consume `@moq/watch` and `<moq-watch-ui>` without importing internal `ui/indicators.ts` helpers, so all changes here are drop-in compatible for downstreams (and let `moq.pro/e2e/src/watch.ts` adopt `out.state`/`out.quality` later if desired).

Completed `player-quality` by exposing the demand-driven `PlayerQuality` snapshot on `Player` and
`<moq-watch>`, using it in the Stats tab and browser quality probes, and retaining independent sink
oracles in interop tests.
