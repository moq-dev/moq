# Watch playback state

## Goal

Give `@moq/watch` callers, the built-in `<moq-watch-ui>`, and CI/interop tests one clear, serializable view of playback state and playback quality without breaking `0.22` APIs: separate autoplay-blocked audio from buffering, drive the UI solely from one combined `player.out.state` signal, and expose one-definition `player.out.quality` telemetry shared with CI and interop tests.

Non-goals: `player.echo`, failed-join events, native player quality definition parity, wire changes, or breaking existing `0.22` signals.

## Plan

Shared constraints across this epic while `version.json` is in `phase = "additive"`:

- **Additive `0.22` public API**: keep existing signals (`broadcast.out.status`, `audio.out.stalled`, `video.out.stalled`, `player.feedback()`, etc.) intact. New fields added to existing exported output types (`Audio.DecoderOutput`, `PlayerOutput`, and `<moq-watch>`'s `out`) stay optional (`?`) on the TypeScript type during `0.22` so `just api-diff --deny js` stays green for structural implementations, while always being populated at runtime; follow [js-telemetry-fields-required](/quest/0.23/js-telemetry-fields-required.md) to make them required in `0.23`.
- **Worker-ready plain data**: [plan-watch-worker](/quest/0.24/plan-watch-worker.md) may move `Player` and its connection into a worker. Keep `player.out.state` and `player.out.quality` plain JSON- and `postMessage`-serializable values (no `Error` instances, DOM nodes, or `@moq/clock` `Duration` class instances, which throw on `JSON.stringify` and drop symbol fields across `postMessage`), and keep quality sampling demand-driven so unobserved players pay zero timer or PROBE cost.
- **Downstream consumers**: `moq.pro`, `hang.live`, `moq.dev`, `studio`, `obs`, and `kixel.ai` consume `@moq/watch` and `<moq-watch-ui>` without importing internal `ui/indicators.ts` helpers, so all changes here are drop-in compatible for downstreams (and let `moq.pro/e2e/src/watch.ts` adopt `out.state`/`out.quality` later if desired).
