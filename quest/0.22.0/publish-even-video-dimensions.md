# [S] Align browser video dimensions to even pixels

## Goal

Browser video renditions in `@moq/publish` round encoded width and height down to the nearest even pixel (2-pixel alignment for 4:2:0 chroma) so both full-size captures (such as 1920×1080) and scaled simulcast rungs (such as 640×360 or 960×540) keep the source aspect ratio instead of rounding down to multiples of 16 (1920×1072, 640×352, 960×528), while retaining 16-pixel alignment wherever the browser or encoder requires it (notably Android Chromium hardware encoders).

Boundaries and non-goals: keep `phase = "additive"` (`just api-diff --deny` passes) with zero public API or wire changes; ABR rendition chaining is tracked separately in [Chain browser video renditions for ABR step-down and recovery](/quest/0.22.x/publish-abr-rendition-chaining.md).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` on [#13804](https://github.com/moq-dev/moq/issues/13804)): ✅ split into `[S]` even video dimensions (respecting 16-pixel encoder alignment where required, e.g. Android Chromium) and a separate `[L]` quest for JS ABR rendition chaining mirroring Rust's `lower` API (rejected: planning even dimensions only and leaving apps to toggle `enabled` manually).

### Root cause

- Both `#runDimensions` (`js/publish/src/video/encoder.ts:980-985`) and `fit` (`js/publish/src/video/encoder.ts:1165-1169`) unconditionally floor `width` and `height` to multiples of `16`. That distorts full-size 1080p (`1920×1080` → `1920×1072`) as well as scaled rungs (`640×360` → `640×352`, `960×540` → `960×528`), including `@moq/room`'s `screenHd`/`screenSd`/`cameraSd` encoders (`js/room/src/local.ts:242-304`).
- Rust's `Rendition::size` (`rs/moq-video/src/encode/rendition.rs:70-83`) aligns to even pixels (`& !1`) for 4:2:0 chroma and refuses zero dimensions.
- Existing tests pin the 16-aligned values across `js/publish/src/video/encoder.test.ts` (`1920×1072` at `:928`, `:1350`, `:1398`, `:2835`, `:2945`, `:2961`; `640×352` at `:2813`; and `fit()`'s `1280×704` at `:3028`, `:3067`, `:3094`).

### Implementation

1. **Even alignment with zero-dimension guard (`js/publish/src/video/encoder.ts`):**
   - Extract a shared alignment helper used by `#runDimensions` and `fit` that floors each scaled side to `align` (`align * Math.floor((side * ratio) / align)`), defaulting to `align = 2` (exact integer I420 plane sizes in `black()` and `probeEncoder()`).
   - Mirror `rs/moq-video/src/encode/rendition.rs:77-82`: if either aligned dimension rounds to `0` (e.g. an extreme `maxPixels` or `maxScale`), throw a clear `Error` instead of configuring a zero-sized `VideoEncoder`.
2. **Respect 16-pixel encoder alignment requirements (`js/publish/src/support/video.ts`, `js/publish/src/video/probe.ts`, `js/publish/src/video/encoder.ts`):**
   - **Android Chromium:** Chromium's `ndk_video_encode_accelerator.cc` (`SetInputBufferLayout`) crops non-16-aligned hardware encoder inputs to multiples of 16 when the device omits stride or slice height, even though `VideoEncoder.isConfigSupported` still reports `supported: true`. Add a dynamic per-call user-agent helper (beside `hardwareReliable()` in `js/publish/src/support/video.ts`, reading `navigator.userAgent` per call so tests can override it) that selects `align = 16` on Android Chromium so hardware encoding never silently loses picture rows.
   - **Probe verification and 16-pixel fallback:** In `probeEncoder` (`js/publish/src/video/probe.ts`), refuse a candidate whose `metadata?.decoderConfig` reports a `codedWidth` or `codedHeight` smaller than the configured `width`/`height` (catching any encoder that silently crops at output time). In `#bestCodec` (`js/publish/src/video/encoder.ts`), if no codec succeeds at 2-pixel alignment and either side is not already a multiple of 16, retry the codec search once with 16-pixel-aligned dimensions and record the accepted alignment on the probe/slot so `fit()` keeps matching it.

### Verification

- Update every pinned 16-aligned assertion in `js/publish/src/video/encoder.test.ts` (`1920×1072` → `1920×1080`, `640×352` → `640×360`, and `fit()`'s `1280×704` → `1280×720` at `:3028`, `:3067`, `:3094`).
- Add deterministic unit tests in `js/publish/src/video/encoder.test.ts` covering:
  - Full-size 1080p (`1920×1080`), scaled 16:9 rungs (`1280×720` with `maxScale: 0.25` → `640×360`; `1920×1080` with `maxScale: 0.25` → `960×540`), and `fit()` downscaling below the ceiling to even dimensions.
  - Odd source dimensions rounding down to even (`1281×721` → `1280×720`) and rejecting settings that round a side to `0`.
  - Android Chromium user agent keeping 16-pixel alignment (`1920×1072`, `640×352`).
  - Codec probe fallback from 2-pixel to 16-pixel alignment when encoders reject non-16 dimensions or report cropped `decoderConfig` dimensions.
- Run `just check` (covering `js/publish` tests, typecheck, lint, dead-code, and `api-diff`).

Public API: none (behavior-only bug fix). Wire: none.

## Related

- [#13804](https://github.com/moq-dev/moq/issues/13804) - parent issue (closed by the `[L]` ABR rendition chaining quest)
- [Chain browser video renditions for ABR step-down and recovery](/quest/0.22.x/publish-abr-rendition-chaining.md) - sibling `[L]` quest from `#13804`
- [Drain old video track whole on codec identity change](/quest/0.22.0/publish-video-codec-change-drain.md) - also edits `js/publish/src/video/encoder.ts`
