# [M] Non-breaking JS fixes from the pre-0.22 API audit

## Goal

Fix the non-breaking leaks, overflow, rendering, and validation bugs uncovered by the pre-`0.22.0` API audit across `@moq/publish`, `@moq/watch`, `@moq/room`, `@moq/video`, `@moq/signals`, `@moq/loc`, `@moq/obs`, `@moq/auth`, and `@moq/stats`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit): ✅ keep breaking API changes in [m2/api-audit](/quest/m2/api-audit/README.md) and place non-breaking bug and validation fixes in `m3` (rejected: bundling non-breaking fixes into `m2`; dropping non-breaking fixes).

Items:

1. **Custom elements (`js/publish/src/element.ts`, `js/watch/src/element.ts`, `js/watch/src/duration.ts`, `js/ui/src/support.ts`, `js/publish/src/ui/element.ts`):**
   - Tear down `Effect`, `MutationObserver`, and `ResizeObserver` on `disconnectedCallback()` (preserving config across reconnects) so unmounting `<moq-publish>` and `<moq-watch>` does not leak observers or trigger unclosed-`Effect` finalizer warnings.
   - Fix `MoqWatch` `Duration` property setters (`delay`, `lookahead`, `stretch`) so they do not round-trip through string formatting and crash on scientific notation.
   - Stop eager default attribute reflection in element constructors, fix `Support` `details="false"` parsing and attribute reflection, and align `@moq/watch/support` feature checks (`AudioWorkletNode`, Firefox >= 143, canvas render) with `@moq/publish/support`.
2. **`@moq/room` (`js/room/src/{local,room}.ts`):**
   - Remove hardcoded `flip: true` on `Local`'s published `cameraBroadcast` (`local.ts:176`) so remote viewers do not see a mirrored feed.
   - Stop `Room` (`room.ts:58-73`) from tearing down and recreating every remote participant when `this.identity` changes.
   - Replace `instanceof Signal` in `Local.#control` with `@moq/signals` branding so duplicate package copies do not break detection.
3. **`@moq/video` (`js/video/src/renderer.ts`):**
   - Clone borrowed `VideoFrame` on ingress before scheduling `requestAnimationFrame` (closing it if cancelled) so callers closing the frame cannot trigger a rAF use-after-close.
4. **`@moq/signals` (`js/signals/src/index.ts`):**
   - Make `Effect.subscribe` a no-op when closed (matching every other `Effect` method) instead of synchronously executing `fn(signal.peek())`.
   - Fix misleading warning messages (`"Signals was garbage collected..."` -> `Effect`, `"Effect.eventListener..."` -> `Effect.event`).
5. **`@moq/loc` (`js/loc/src/index.ts`):**
   - Short-circuit rescaling when `activeTimescale === DEFAULT_TIMESCALE` and use `BigInt` for `(timestamp * DEFAULT_TIMESCALE) / activeTimescale` so timestamps past ~2.5 hours at 1 MHz do not overflow 53-bit JS numbers.
6. **`@moq/obs` and `@moq/publish` (`js/obs/src/`, `js/publish/src/source/file.ts`):**
   - Add an optional `AbortSignal` / connect timeout to `@moq/obs` `connect()` so a hanging socket can be cancelled, and add optional `token?: string` on `Source` (`addSource`).
   - Add `out.error` to `Publish.Source.File` instead of only logging decode failures to `console.error`.
7. **`@moq/auth`, `@moq/stats`, `@moq/msf`, and `@moq/net` additive & validation fixes (`js/auth/src/contract.ts`, `js/auth/src/cli.ts`, `js/stats/src/{frame,track}.ts`, `js/msf/src/catalog.ts`, `js/net/src/error.ts`):**
   - Constrain `Request.end.duration` to finite non-negative numbers and `Peer.expires` to `UnixSecondsSchema`; fix `js/auth` CLI `--issued 0` and strict integer parsing in `parseUnixTimestamp`.
   - Constrain `js/stats` `counter` to non-negative integers and validate `epoch` in `bucketTrack`.
   - Add `generatedAt` and `isComplete` to `js/msf` `CatalogSchema` / `WireCatalogSchema`, export `DEFAULT_NAME = "catalog"`, and constrain `jitter` and `delay` to finite non-negative numbers.
   - Add missing `StreamCode.WrongSize` (`0x37`) to `js/net/src/error.ts`.

Public API: additive only (`AbortSignal`, `Source.token`, `Source.File.out.error`, `js/msf` fields/`DEFAULT_NAME`, `StreamCode.WrongSize`). Wire: none. Add targeted unit tests for each fix.

## Related

- [Pre-0.22 public API audit fixes](/quest/m2/api-audit/README.md) - breaking API counterpart in m2
- [Fix JS media, MSF, LOC, OBS, stats, and publisher edge cases](/quest/m3/js-media-edge-cases.md) - earlier JS edge-case quest
