# [S] Default @moq/room Member.muted to false and @moq/publish ScreenProps.audio to true

## Goal

Remote participants in `@moq/room` (`Member.muted`) start unmuted (`false`, matching `@moq/watch`'s `Player`), and screen shares in `@moq/publish` (`ScreenProps.audio`) request audio by default (`true`, matching its own docstring *"or false to capture video only"*).

Non-goals: changing `Room.Local` microphone/camera/screen `enabled: false` consent defaults, or changing `<moq-publish>` UI pristine mute state.

## Plan

Decided 2026-12-15 (maintainer, `/quest-plan` opt-in behaviors audit):
- ✅ Flip both `Member.muted` default to `false` and `ScreenProps.audio` default to `true` (rejected: flipping only one; keeping both as-is).

Steps:
- `js/room/src/remote.ts`: change `readonly muted = new Signal(true)` to `new Signal(false)` and update its doc comment and `js/room/README.md`.
- `demo/web/src/meet.ts`: remove the now-redundant `member.muted.set(false)` workaround (line 192).
- `js/publish/src/source/screen.ts`: default `this.audio` to `true` when `props?.audio === undefined` and pin `systemAudio: "exclude"` in `getDisplayMedia` (resolving the feedback TODO at lines 89–90 so whole-screen shares do not echo remote participants' voices while tab audio remains available). Check `js/room/src/local.ts` and `js/publish/src/element.ts` to verify no unintended double-audio or feedback regressions (note `js/publish/src/ui/` still sets `muted = true` when selecting screen in the UI if appropriate).
- Update unit tests in `js/room` and `js/publish` and run `just js check` + package tests.

Public API: default value changes only (no type or signature break). Wire: none.
