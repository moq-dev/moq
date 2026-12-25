# [S] Expose audio encoder error, retry, and gesture-blocked state on @moq/publish and @moq/room

## Goal

`Publish.Audio.Encoder` surfaces config/probe failures on `out.error` and exposes `retry()` (rebuilding a failed capture graph when needed), and `@moq/room`'s `Local.Microphone` and `Local.Screen["audio"]` expose optional `error?`, `retry?`, and `blocked?: Getter<boolean>` (true only while waiting for a user gesture) so room apps can tell a live mic/share from a failed audio encoder or gesture-blocked AudioContext and let users recover without reloading.

Non-goals: making the new `@moq/room` fields required in `0.22.x` (kept optional for additive compatibility and promoted to required in `0.23` via [js-telemetry-fields-required.md](/quest/0.23/js-telemetry-fields-required.md)), or changing video recovery (already shipped in [moq-dev/moq#13505](https://github.com/moq-dev/moq/pull/13505)). Items 2 and 3 of [moq-dev/moq#14078](https://github.com/moq-dev/moq/issues/14078) already merged in [moq-dev/moq#14083](https://github.com/moq-dev/moq/pull/14083) and [moq-dev/moq#14088](https://github.com/moq-dev/moq/pull/14088), so this quest closes both `#14077` and `#14078`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14077](https://github.com/moq-dev/moq/issues/14077) and [moq-dev/moq#14078](https://github.com/moq-dev/moq/issues/14078)): ✅ make `Audio.Encoder.out.error` report config/probe failures (as `#13505` did for video), add `Audio.Encoder.retry()`, rebuild the capture graph on retry, add optional `error?`, `retry?`, and separate optional `blocked?: Getter<boolean>` (true only while waiting for user gesture) to `Local.Microphone` and `Local.Screen["audio"]`, update `doc/lib/js/room.md` and API snapshots, and extend [js-telemetry-fields-required.md](/quest/0.23/js-telemetry-fields-required.md) so the new optional fields become required in `0.23` (rejected: omitting gesture-blocked state).

Verified state on `main`:
- `js/publish/src/audio/encoder.ts:200-202, 439-450, 563-581, 816-821`: `Audio.Encoder.out.error` currently mirrors only `this.#current(effect).error` (runtime encode failures latched on the slot); config/probe throws in `#runConfig` / `#runCatalog` increment `#failures` without surfacing on `out.error`, and `#rearm()` is private with no public `retry()` method (unlike `Video.Encoder.retry()` at `js/publish/src/video/encoder.ts:1181-1184`).
- `js/publish/src/audio/capture.ts:166-179, 200-213`: `Audio.Capture.blocked` (`@internal`) is `Computed<"gesture" | "failed" | undefined>` backed by `#waiting` (gesture) and `#failures` (graph-build errors), with no retry hook to rebuild a failed capture graph.
- `js/room/src/local.ts:285-339, 375-383, 417-458`: `Local.Camera` and `Local.Screen` already expose optional `error?: Getter<Error | undefined>` and `retry?(): void` via `recovery(...)`, while `microphoneAudio` and `screenAudio` stay constructor-local and `Local.Microphone` and `Local.Screen["audio"]` omit `error?`, `retry?`, and `blocked?`.
- `doc/lib/js/room.md:40`: documents `local.camera.error` / `local.screen.error` and `retry()`, not microphone or screen audio recovery/gesture-blocked state.

Implementation guidance:
- **`@moq/publish` (`js/publish/src/audio/capture.ts`, `js/publish/src/audio/encoder.ts`)**:
  - Surface config/probe errors and capture-graph build errors onto `Audio.Encoder.out.error` (matching `Video.Encoder`'s pattern from `#13505`).
  - Add a retry mechanism on `Audio.Capture` (internal or public as needed) to clear `#failures` and rebuild the capture graph, and expose additive `Audio.Encoder.retry(): void` to rearm a latched slot error, re-run failed config/probe resolution, and rebuild a failed capture graph.
- **`@moq/room` (`js/room/src/local.ts`)**:
  - Add optional `readonly error?: Getter<Error | undefined>`, `retry?(): void`, and `readonly blocked?: Getter<boolean>` (true only when `capture.blocked === "gesture"`, never for `"failed"`) to `Local.Microphone` and `Local.Screen["audio"]`, forwarding `microphoneAudio` / `screenAudio` and their captures.
  - Keep all new interface members optional (`?`) in `0.22.x` so `just api-diff --deny` passes for structural implementations.
- **Docs, snapshots, and tests**:
  - Update `doc/lib/js/room.md` and regenerate `js/publish/api/index.api.md` and `js/room/api/index.api.md` via `just js fix`.
  - Add unit tests in `js/publish/src/audio/` and `js/room/src/local.test.ts` covering config/probe failure reporting, capture-graph rebuild on `retry()`, and `blocked` staying true only while waiting on a user gesture.

Public API: additive (`Publish.Audio.Encoder.retry()` and optional `error?`, `retry?`, `blocked?` on `Local.Microphone` and `Local.Screen["audio"]`). Wire: none.

## Closes

- [#14077](https://github.com/moq-dev/moq/issues/14077)
- [#14078](https://github.com/moq-dev/moq/issues/14078)

## Related

- [Make 0.22.x telemetry fields required in @moq/watch, @moq/publish, and @moq/room](/quest/0.23/js-telemetry-fields-required.md) - promotes the new optional `Local.Microphone` and `Local.Screen["audio"]` fields to required in `0.23`
