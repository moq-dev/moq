# [S] Report autoplay-blocked audio separately from buffering

## Goal

Blocked browser autoplay audio is reported as `audio.out.blocked` on `@moq/watch`'s `Audio.Decoder`, never counts as buffering, and shows a `"Tap for sound"` prompt in `<moq-watch-ui>` that clears once a user gesture unlocks playback. Real audio stalls (audio enabled, `AudioContext` running, ring starved) continue to show as buffering.

Non-goals: combining all player states (next quest) or removing `audio.out.stalled`.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` of [moq-dev/moq#12919](https://github.com/moq-dev/moq/issues/12919)):
- ✅ Land `audio.out.blocked` first as child 1 of the watch playback state epic: expose `audio.out.blocked`, exclude blocked autoplay from buffering while keeping real audio stalls showing as buffering (per `#10681`), and show `"Tap for sound"` in the built-in UI (rejected: bundling into one large PR with combined player state and quality; suppressing real audio stalls from buffering; exposing raw `context.state !== "running"` as blocked).

Verified state on `main` (`792f1317d2`):
- `js/watch/src/audio/buffer.ts:329` initializes `AudioBuffer.#stalled` to `true`, and only worklet `"state"` messages update it (`:435-442`). When autoplay blocks the `AudioContext`, the worklet never runs `process()`, so `audio.out.stalled` stays `true` indefinitely.
- `js/watch/src/ui/indicators.ts:107-112` computes `audioStalled` from `audio.in.enabled && !!audio.source.out.config && controls.delay !== "instant" && audio.out.stalled`, causing `:59-64` to show an infinite buffering spinner whenever audio is unmuted before a user gesture (for example, `demo/web/src/index.ts:281` unmuting the active tile).
- `js/watch/src/audio/decoder.ts:499` tracks `#suspended` (`context.state !== "running"`), but `#runEnabled` (`:603-606`) deliberately calls `context.suspend()` when `#idle` (`:361-365`, no active rendition and ring drained/silent) so idle tiles pay no audio-thread CPU. Therefore `blocked` cannot simply mirror `#suspended`.
- `js/browser/src/gesture.ts:20-38` (`Browser.Gesture.unlock`) already returns a `Getter<boolean>` (`running`) mirroring `context.state === "running"` across `statechange` (including Safari's `"interrupted"` state) and retrying `context.resume()` on `pointerdown`, `pointerup`, and `keydown`. `js/watch/src/audio/decoder.ts:619` currently discards that return value.

Implementation guidance:
- **`Audio.Decoder` (`js/watch/src/audio/decoder.ts`)**:
  - Add `blocked?: Getter<boolean>` to `Audio.DecoderOutput` (optional on the type during `0.22` `phase = "additive"` so `just api-diff --deny js` stays green for structural implementations, matching `jitter?` at `:108`; always backed by a `Signal<boolean>(false)` on `Decoder`).
  - In `#runEnabled` (`:598-622`), consume the `running` signal returned by `Browser.Gesture.unlock(effect, context)` and drive `#out.blocked` to `true` only while audio actively wants to play (`this.in.enabled`, `!this.sync.out.instant`, `!this.#idle`, and `context` exists) and the context remains blocked from starting (distinguishing an autoplay block from a brief pending `context.resume()` right after unmute or waking from idle suspend, e.g. via a short grace timer or lack of user activation while still suspended, so permitted resumes never flash `"Tap for sound"`). Clean up `#out.blocked` to `false` when disabled, idle-suspended, `"instant"`, or on teardown.
  - Keep `audio.out.stalled` semantics unchanged so existing callers and real audio stalls (`#10681`) behave identically once the context is running.
- **Indicators and `<moq-watch-ui>` (`js/watch/src/ui/`)**:
  - In `js/watch/src/ui/indicators.ts:107-112`, exclude blocked audio from `audioStalled` (`!effect.get(audio.out.blocked) && ...`) and expose `audioBlocked` in the indicators object so blocked autoplay never triggers the buffering spinner while video is playing.
  - Add a `"Tap for sound"` control/notice component under `js/watch/src/ui/components/` (build on the shared `notice.ts`) and wire it in `js/watch/src/ui/element.ts` when `audioBlocked` is true (hidden when paused, offline, refused, or unsupported; tapping/clicking it unlocks audio via gesture activation and clears the prompt without obscuring controls).
  - Update `js/watch/src/ui/stats.ts:129` so the Audio card shows `(blocked)` rather than `(buffering)` while `watch.audio.out.blocked?.peek()` is true.
- **Verification**:
  - Unit tests in `js/watch/src/audio/decoder.test.ts`: `audio.out.blocked` is `false` while muted/disabled, idle-suspended, or in `"instant"` delay; `true` when enabled with an active rendition and suspended context; flips to `false` on `statechange` to `"running"` and back to `true` on `"interrupted"`.
  - Unit tests in `js/watch/src/ui/indicators.test.ts`: blocked audio yields `buffering: false` and `audioBlocked: true`; a real audio stall with a running context still yields `buffering: true`.
  - Browser test in `test/interop/clients/js/harness.browser.ts` (under autoplay-blocked policy): no `.buffering` spinner appears while video plays with blocked audio, `"Tap for sound"` is visible, and clicking it unlocks audio and hides the prompt.
  - Update `js/watch/api/index.api.md` via `just js fix` and verify `just api-diff --deny js` passes.

Public API: additive `Audio.DecoderOutput.blocked?: Getter<boolean>` in `@moq/watch` (always present on `Audio.Decoder`; made required in `0.23`). Wire: none.

## Closes

- [#12919](https://github.com/moq-dev/moq/issues/12919)
