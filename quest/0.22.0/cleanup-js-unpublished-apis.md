# [S] Clean up unpublished JS APIs (@moq/auth, @moq/room, @moq/publish, @moq/watch)

## Goal

Before the `0.22.x` patch release, clean up six unpublished JS API warts: drop `direct?` from `@moq/watch` (keeping `consumeBroadcast` in `@moq/net`), rename `@moq/auth` `export namespace path` to `Path`, give `@moq/room` `Roster` named `RosterInput`/`RosterOutput`/`RosterProps` types, fix `@moq/publish` `Source.Screen` `audio: undefined` inconsistency, expose a public reactive `Getter` + guard for borrowed `connection` on `<moq-watch>`/`<moq-publish>`, and expose `Sync.seek()` publicly on `@moq/watch`.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` pre-`0.22.x` audit):
- ✅ Drop `BroadcastInput.direct?`, `PlayerInput.direct?`, and `<moq-watch>.direct` ([moq-dev/moq#11130](https://github.com/moq-dev/moq/pull/11130)) before `0.22.1` and replace with a clean single source union in [quest/0.23/watch-direct-source-union.md](/quest/0.23/watch-direct-source-union.md), keeping `Session`/`Connection.consumeBroadcast` in `@moq/net` (rejected: shipping the parallel overriding `direct?` flag in `0.22.1`).
- ✅ Fix `@moq/auth` `path -> Path` ([moq-dev/moq#11750](https://github.com/moq-dev/moq/pull/11750)), `@moq/room` `Roster` named types, `@moq/publish` `Source.Screen` `undefined` mismatch ([moq-dev/moq#12226](https://github.com/moq-dev/moq/pull/12226)), and `<moq-watch>`/`<moq-publish>` borrowed `connection` ([moq-dev/moq#12257](https://github.com/moq-dev/moq/pull/12257)) before `0.22.1` (rejected: leaving any of them for `0.23`).
- ✅ Keep DVR `mode` + `seek` ([moq-dev/moq#12103](https://github.com/moq-dev/moq/pull/12103), [moq-dev/moq#12361](https://github.com/moq-dev/moq/pull/12361)) on `main` and expose `Sync.seek()` publicly for headless callers (with `0.23` shim cleanup tracked in [quest/0.23/js-022-additive-shims.md](/quest/0.23/js-022-additive-shims.md)).

Steps:
- `js/watch`: remove `direct` from `BroadcastInput`, `PlayerInput`, `Broadcast`, `Player`, and `<moq-watch>` (and its tests/docs), keeping `@moq/net` `Session.consumeBroadcast` and `Connection.consumeBroadcast` intact. Remove `@internal` from `Sync.seek()` so headless callers composing `Sync` + decoders can seek.
- `js/auth/src/index.ts`: rename `export * as path` to `export * as Path` (matching PascalCase namespaces across `@moq/*`).
- `js/room/src/roster.ts` & `index.ts`: export named `RosterInput`, `RosterOutput`, `RosterProps`, and `Participant` (or `Roster.Participant`) types and define `RoomInput = RosterInput & { viewers: ... }` instead of leaking inline `Omit<RoomProps, "viewers">` and `Pick<RemoteInput, Paths.Kind>`.
- `js/publish/src/source/screen.ts`: make `{ audio: undefined }` and `screen.audio.set(undefined)` consistent (defaulting `undefined` to `true`, or narrowing `screen.audio` to `Signal<Audio.Constraints | boolean>` defaulting to `true`) and fix the JSDoc.
- `js/watch/src/element.ts` & `js/publish/src/element.ts`: expose a public reactive connection `Getter` (instead of `@internal activeConnection`) and document/warn or handle `el.url`/`el.versions` cleanly while a borrowed connection is attached.
- Regenerate all affected `js/*/api/*.api.md` reports and verify `just api-diff --deny --changed=origin/release js` passes cleanly.

Public API: cleans up unpublished JS exports in `@moq/auth`, `@moq/room`, `@moq/publish`, and `@moq/watch`. Wire: none.

## Related

- [Replace @moq/watch direct mode with a discriminated source union](/quest/0.23/watch-direct-source-union.md) - re-adds direct broadcast watching cleanly in `0.23`
- [Clean up 0.22.x JS additive optional shims](/quest/0.23/js-022-additive-shims.md) - removes `MutationObserver` and optional `mode?`/`routes?`/`thumbnail?` shims in `0.23`
