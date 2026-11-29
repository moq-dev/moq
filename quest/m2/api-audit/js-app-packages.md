# [L] Fix breaking APIs across @moq/obs, @moq/room, @moq/signals, @moq/publish, @moq/watch, and @moq/video

## Goal

The high-level browser and application TypeScript packages ship consistent units (`bps`), reactive `in`/`out` (`GetterInit`/`Getter`) shapes, clean root exports, and valid custom-element and signal contracts in `0.22.0`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Take all high-level JS breaking API fixes in `m2` and non-breaking bugs in `m3` (rejected: skipping `MoqWatch.catalog`/`Chat`/`MemberProps` renames; Drop).
- ✅ Unify `@moq/publish` and `@moq/watch` reactive shapes and naming in `m2` (rejected: small mismatches only; leave as-is).
- Non-breaking runtime bugs (`<moq-publish>`/`<moq-watch>` disconnect leaks and `Duration` setter scientific notation, `@moq/room` hardcoded `flip: true` and `Room.identity` teardown, `@moq/video` rAF `VideoFrame` clone, `@moq/signals` closed `Effect.subscribe`, `@moq/obs` connect timeout + `Source.token`, `Source.File` `out.error`, `Support` drift) live in [api-audit-js-fixes](/quest/m3/api-audit-js-fixes.md) in `m3`.

Changes:

1. **`@moq/obs` (`js/obs/src/obs.ts`):**
   - Change `Config.video` and `Config.audio` bitrate from kbps to **bps** under a renamed field (e.g. `bitrateBps`, or a typed bitrate object), declare `bitrate?: never` on the TS config types, and reject a legacy `bitrate` property at runtime before modifying the OBS profile so neither typed variables nor JS callers silently publish at the profile's old bitrate.
   - Type `Stats.bitrate` as optional `bitrate?: number`, and remove `public static Obs.make` from the public class surface.
2. **`@moq/room` (`js/room/src/`):**
   - Namespace the 21 low-level metadata and path exports instead of dumping them at package root.
   - Remove `hang.live`-only `TRACK.chat`, `TRACK.location`, and `HangCatalog.{chat,location}` (resolving the `TRACK.chat` vs `Chat.TRACK` collision).
   - Hide `Remote.{attach,detach,empty}` from public API.
   - Rename `Chat.Publisher.finish()` to `close()` (or add `close()`) and `Chat.Subscriber.recv()` to `next()`.
   - Change `Member`'s positional constructor to a `MemberProps` object matching `Room`/`Local`/`Remote`.
   - Fix `Local` exposing writable `Signal<boolean>` for `GetterInit<boolean>` inputs (which silently diverges when a read-only `Getter` is passed).
3. **`@moq/signals` (`js/signals/`):**
   - Change all exported `*Output` types across `@moq/video`, `@moq/publish`, and `@moq/watch` from writable `Signal<T>` to `Getter<T>` (`Readonlys<...>`).
   - Move `@moq/signals/dom` out of `@moq/signals`'s public exports into private `@moq/ui`.
   - Relax `js/signals/package.json` `peerDependencies` (`"react": ">=18"`, remove `"@types/react"` from `peerDependencies`).
   - Add `watch()` to `Getter<T>`, and update `useSignal` (`js/signals/src/react.ts`) to accept `Getter<T> & Setter<T>` without treating function-valued signals as updaters.
4. **`@moq/publish`, `@moq/watch`, and `@moq/video` unification and leak removal:**
   - Unify `@moq/publish` onto the `in` (`GetterInit`) / `out` (`Getter`) pattern used by `@moq/watch` and `@moq/video` (including `Publish.Broadcast` `out.active` instead of top-level `net`, `Audio.EmitterProps.decoder` instead of `source`, consistent `Stats` field names `{ frames, bytes }`, and exported `*Props` types on every class).
   - Fix asymmetric `MoqWatch.catalog` getter/setter (`js/watch/src/element.ts`) so input vs effective output are distinct and consistent.
   - Allow `OffscreenCanvas` in `Watch.Video.Renderer` and `Publish.Preview.Renderer` (matching `@moq/video`), and export `Status` (`js/watch/src/broadcast.ts`) and `Presentation`/`Dimensions` (`js/video/src/index.ts`).
   - Hide accidental public exports: `parseCatalogFormat` (`js/watch/src/element.ts`), `Device.capture` (`js/publish/src/source/device.ts`), `CatalogProducer.serve` (`js/publish/src/catalog.ts`), and runtime `export *` leaks of `@internal` helpers in `js/watch/src/text/index.ts` and `js/publish/src/index.ts`.

Public API: breaking in `@moq/obs`, `@moq/room`, `@moq/signals`, `@moq/publish`, `@moq/watch`, and `@moq/video`. Wire: none.

## Related

- [Non-breaking JS fixes from the pre-0.22 API audit](/quest/m3/api-audit-js-fixes.md) - non-breaking browser and JS package fixes
