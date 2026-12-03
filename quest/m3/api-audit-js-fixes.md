# [M] Non-breaking JS fixes from the pre-0.22 API audit

## Goal

Fix the non-breaking leaks, overflow, rendering, and validation bugs uncovered by the pre-`0.22.0` API audit across `@moq/publish`, `@moq/watch`, `@moq/room`, `@moq/video`, `@moq/signals`, `@moq/obs`, `@moq/auth`, and `@moq/stats`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit): ✅ keep breaking API changes in `m2/api-audit` and place non-breaking bug and validation fixes in `m3` (rejected: bundling non-breaking fixes into `m2`; dropping non-breaking fixes).

Items:

1. **Custom elements (`js/publish/src/element.ts`, `js/watch/src/element.ts`, `js/watch/src/duration.ts`, `js/ui/src/support.ts`, `js/publish/src/ui/element.ts`):**
   - Tear down `Effect`, `MutationObserver`, and `ResizeObserver` on `disconnectedCallback()` (preserving config across reconnects) so unmounting `<moq-publish>` and `<moq-watch>` does not leak observers or trigger unclosed-`Effect` finalizer warnings.
   - Fix `MoqWatch` `Duration` property setters (`delay`, `lookahead`, `stretch`) so they do not round-trip through string formatting and crash on scientific notation.
   - Stop eager default attribute reflection in element constructors, fix `Support` `details="false"` parsing and attribute reflection, and align `@moq/watch/support` feature checks (`AudioWorkletNode`, Firefox >= 143, canvas render) with `@moq/publish/support`.
2. **`@moq/room` (`js/room/src/{local,room}.ts`):**
   - Remove hardcoded `flip: true` on `Local`'s published `cameraBroadcast` (`local.ts:176`) so remote viewers do not see a mirrored feed.
   - Stop `Room` (`room.ts:58-73`) from tearing down and recreating every remote participant when `this.identity` changes.
3. **`@moq/video` (`js/video/src/renderer.ts`):**
   - Clone borrowed `VideoFrame` on ingress before scheduling `requestAnimationFrame` (closing it if cancelled) so callers closing the frame cannot trigger a rAF use-after-close.
4. **`@moq/signals` (`js/signals/src/index.ts`):**
   - Make `Effect.subscribe` a no-op when closed (matching every other `Effect` method) instead of synchronously executing `fn(signal.peek())`.
   - Fix misleading warning messages (`"Signals was garbage collected..."` -> `Effect`, `"Effect.eventListener..."` -> `Effect.event`).
5. **`@moq/obs` and `@moq/publish` (`js/obs/src/`, `js/publish/src/source/file.ts`):**
   - Add an optional `AbortSignal` / connect timeout to `@moq/obs` `connect()` so a hanging socket can be cancelled, and add optional `token?: string` on `Source` (`addSource`).
   - Add `out.error` to `Publish.Source.File` instead of only logging decode failures to `console.error`.
6. **`@moq/auth`, `@moq/stats`, `@moq/msf`, and `@moq/net` additive & validation fixes (`js/auth/src/contract.ts`, `js/auth/src/cli.ts`, `js/stats/src/{frame,track}.ts`, `js/msf/src/catalog.ts`, `js/net/src/error.ts`):**
   - Constrain `Request.end.duration` to finite non-negative numbers and `Peer.expires` to `UnixSecondsSchema`; fix `js/auth` CLI `--issued 0` and strict integer parsing in `parseUnixTimestamp`.
   - Constrain `js/stats` `counter` to non-negative integers and validate `epoch` in `bucketTrack`.
   - Add `generatedAt` and `isComplete` to `js/msf` `CatalogSchema` / `WireCatalogSchema`, export `DEFAULT_NAME = "catalog"`, and constrain `jitter` and `delay` to finite non-negative numbers.
   - Add missing `StreamCode.WrongSize` (`0x37`) to `js/net/src/error.ts` and verify all registered stream error names, scope, and numeric codes while preserving raw unknown codes (JS half of [moq-dev/moq#10209](https://github.com/moq-dev/moq/issues/10209); [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) requires this quest and closes `#10209` once the UniFFI half also lands).

Public API: additive only (`AbortSignal`, `Source.token`, `Source.File.out.error`, `js/msf` fields/`DEFAULT_NAME`, `StreamCode.WrongSize`). Wire: none. Add targeted unit tests for each fix.

## Waiting

- Maintainer: What lifetime should the public `signals`, connection, and media handles have when a publish or watch element leaves the DOM?
  - Preserve handle identity across reconnects and document `element.signals.close()` for permanent disposal (Recommended) - DOM observers and reflection already stop on disconnect, and application subscriptions and source settings survive.
  - Close and rebuild the public handles on each mount - This eliminates the remaining unclosed-Effect diagnostics for discarded elements, but applications holding those handles must rebind after reconnect.
- Maintainer: How should `Source.token` reach the native OBS source? The installed plugin reads only the URL and broadcast settings.
  - Add a native bearer-token setting alongside the JS option (Recommended) - This keeps credentials out of the visible source URL and expands the change to the OBS plugin.
  - Write the token into the source URL’s existing `jwt` query parameter - This works with existing plugin releases and leaves the credential visible in source properties.

## Related

- [Fix JS media, MSF, LOC, OBS, stats, and publisher edge cases](/quest/m3/js-media-edge-cases.md) - earlier JS edge-case quest
- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - carries the UniFFI half (`StreamError::NotSupported`) of [moq-dev/moq#10209](https://github.com/moq-dev/moq/issues/10209)
