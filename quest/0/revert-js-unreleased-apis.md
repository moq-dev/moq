# [M] Revert unreleased JS SDK APIs (#14473, #14497, #14509, #14389, #14494 cameraError)

## Goal

Revert five unreleased `0.22` JS SDK public API additions from `main` before the next `release` cut: `#14473` (`@moq/watch` 10-entrypoint split and root deprecations), `#14497` (`@moq/net` JS-only `Connection.diagnostics` and `reconnects`), `#14509` (`@moq/room` asymmetric `Local` screen capture/renditions), `#14389` (`@moq/room` flat `Member` video/pan controls and `Audio.Emitter` pan), and the public `MoqPublish.cameraError` property from `#14494`: while preserving `#14494`'s React/Vite integration documentation fixes. Restore default `console.warn`/`console.error` diagnostics in `js/net` and match the published `origin/release` JS API surface across `@moq/net`, `@moq/watch`, `@moq/publish`, and `@moq/room`.

Non-goals: keeping any of those five public API surfaces in `0.22`, redesigning their replacements now (punted to `0.23`), or reverting `#14494`'s `doc/lib/js/frameworks.md` guidance (update only references to `cameraError` / subpath imports).

## Plan

Decided 2026-12-27 (maintainer, `/quest-plan` audit of Dec 26-27 merges): ✅ revert all five unreleased JS SDK public APIs (`#14473`, `#14497`, `#14509`, `#14389`, and `#14494`'s `cameraError`, keeping `#14494`'s React/Vite docs), drop `/quest/0.23/watch-drop-eager-barrels.md`, and punt unified replacements to `0.23` (rejected: keeping `@moq/room` `#14509`/`#14389` in `0.22`; keeping `#14497`/`#14509`/`#14389` and fixing bugs in place). None of these commits have shipped on `origin/release`, so reverting now is patch-safe with zero semver break.

Exact commits to revert (reverse chronological order to minimize conflicts):

1. **`429f68408d` (`#14473`, `@moq/watch` split entry points)**:
   - Remove the 5 subpath entry points (`/audio`, `/video`, `/text`, `/thumbnail`, `/player`), restore direct root exports without `@deprecated` tags, restore non-side-effectful `Player`/`MoqWatch` fields, and revert `#14473`'s `renderer.ts` change (now at `js/browser/src/video/renderer.ts` after `#14534`, preserving `#14534`'s shared WebGPU consolidation while removing `#14473`'s un-raced `gpu.probe()` regression).
   - Keep `ee0163fba7` (`#14326`, lazy MSF converter dynamic import in `broadcast.ts`) intact.
2. **`499a3df916` (`#14497`, `js/net` `Connection.diagnostics` & `reconnects`)**:
   - Remove `js/net/src/connection/diagnostics.ts`, `Connection.diagnostics`, `Connection.reconnects`, and `DiagnosticEvent` / `Diagnostics` API exports.
   - Restore `console.warn`/`console.error` logging across `reload.ts`, `lite/connection.ts`, `ietf/connection.ts`, `lite/subscriber.ts`, `ietf/subscriber.ts`, `forward.ts`, and `pool.ts` (which also eliminates the double `session_failed` recording in `lite/error.ts`).
   - Note: `#14496` (`c5697d3d84`) also touched `js/net/api/index.api.md` and `js/net/src/index.ts`; coordinate cleanly if `/quest/0/revert-url-redact-and-renew.md` has not landed yet.
3. **`32c4639b92` (`#14509`, `@moq/room` `Local` `onDemand` & screen capture/renditions)** and **`21f3a77273` (`#14389`, `@moq/room` `Member` headless video controls & stereo pan)**:
   - Revert both commits cleanly (resolving doc/README/local overlaps from `#14490`, `#14469`, and `#14552`, keeping `#14552`'s audio encoder error/retry/blocked fields on `Local.Microphone` and `Local.Screen["audio"]`), removing the asymmetric `LocalProps` screen config, flat `Member` `visible`/`target`/`pan` controls, and `Audio.Emitter` `pan` (eliminating the `clampPan(NaN)` crash).
4. **`bb4c441805` (`#14494`, `MoqPublish.cameraError`): partial revert**:
   - Revert `readonly cameraError` from `js/publish/src/element.ts` and `js/publish/api/element.api.md` (returning `#cameraError` to internal UI-picker state or reverting `element.ts` cleanly) and remove `cameraError` from docs/tests.
   - Keep `#14494`'s React/Vite integration guidance in `doc/lib/js/frameworks.md` (scrubbing any `cameraError` or `#14473` subpath references).

Validation:

- Run `just js fix`, `just js check`, `just js test`, `just api-diff --deny --changed=origin/main`, `just test interop --all`, and `quest gate just ci`.
- Confirm `js/net/api/`, `js/watch/api/`, `js/publish/api/`, and `js/room/api/` contain none of the reverted exports.

Public API: removes unreleased `main`-only JS exports before publication (patch-safe against `origin/release`). Wire: none.

## Related

- [Revert #14496 URL redaction, extract_jwt, and @moq/auth renew()](/quest/0/revert-url-redact-and-renew.md) - touches `js/net/api/index.api.md`
- [Redesign @moq/watch bundle split and @moq/publish source errors in 0.23](/quest/0.23/js-watch-bundle-and-publish-errors.md) - `0.23` successor for `#14473` and `#14494`
- [Redesign @moq/room Local and Member controls in 0.23](/quest/0.23/js-room-symmetric-controls.md) - `0.23` successor for `#14509` and `#14389`
- [Design cross-language Connection diagnostics in 0.23](/quest/0.23/cross-language-connection-diagnostics.md) - `0.23` successor for `#14497`
