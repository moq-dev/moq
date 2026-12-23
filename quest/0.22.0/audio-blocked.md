# [S] Fix autoplay-blocked audio spinner and show Tap for sound in moq-watch-ui

## Goal

Blocked browser autoplay audio never shows as a buffering spinner in `<moq-watch-ui>`, and instead shows a `"Tap for sound"` prompt that clears once a user gesture unlocks playback, without adding a throwaway optional `?` public field on `Audio.DecoderOutput` in `0.22.0`. Real audio stalls (audio enabled, `AudioContext` running, ring starved) continue to show as buffering.

Non-goals: adding public `audio.out.blocked`, `player.out.state`, or `player.out.quality` APIs (all land as clean required fields on day 1 in [watch-playback-state](/quest/0.23/watch-playback-state/README.md) in `0.23`), or removing `audio.out.stalled`.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ fix the autoplay-blocked buffering spinner and `"Tap for sound"` prompt internally in `0.22.0` with **no public `@moq/watch` API change** (reversing the additive `Audio.DecoderOutput.blocked?: Getter<boolean>` `?` shim; expose `audio.out.blocked`, `player.out.state`, and `player.out.quality` as required fields on day 1 in `0.23`).

- Track blocked autoplay state internally on `Audio.Decoder` (`@internal`, consuming `Browser.Gesture.unlock(effect, context)` only while audio actively wants to play and is neither disabled, idle-suspended, nor `"instant"`), keeping `audio.out.stalled` unchanged for real audio stalls (`#10681`).
- Exclude blocked audio from `audioStalled` in `js/watch/src/ui/indicators.ts`, wire `"Tap for sound"` in `js/watch/src/ui/element.ts` (hidden when paused, offline, refused, or unsupported), and show `(blocked)` in `js/watch/src/ui/stats.ts`.
- Verify with unit tests (`decoder.test.ts`, `indicators.test.ts`) and browser autoplay-blocked test (`test/interop/clients/js/harness.browser.ts`), with `just api-diff --deny js` showing zero public API change.

Public API: none (public `audio.out.blocked` lands required in `0.23`). Wire: none.

## Closes

- [#12919](https://github.com/moq-dev/moq/issues/12919)
