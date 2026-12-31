# [M] Replace internal FFmpeg/libav audio fallback with pure-Rust kodecs-opus and kodecs-aac WASM

## Goal

Replace the internal WebCodecs audio fallback in `@moq/browser`, `@moq/watch`, and `@moq/publish` (currently bundling **2.02 MiB** / `2,084,709 B` of FFmpeg-9.0/Emscripten WASM via `@moq/libav` + `@kixelated/libavjs-webcodecs-polyfill` + `js/common/vite-plugin-libav.ts` into each package's `dist/assets/`) with tiny pure-Rust `kodecs-opus` (encode + decode, honoring `opus.application` `"voip"` / `"audio"` / `"lowdelay"` and tolerating `opus.signal` to close [#13582](https://github.com/moq-dev/moq/issues/13582)) and lazy-loaded `kodecs-aac` (AAC-LC `mp4a.40.2` / `mp4a.67`, HE-AAC `mp4a.40.5`, HE-AACv2 `mp4a.40.29` decode) `wasm32` modules (~10x smaller, zero FFmpeg, zero Emscripten), keeping both `@moq/watch/dist/assets/*` and `@moq/publish/dist/assets/*` self-contained (preserving the documented `Watch.assets(...)` / `Publish.assets(...)` self-hosting contract) and keeping the published `@moq/libav` package intact in the workspace so `0.23.x` remains strictly semver-additive.

Non-goals: deleting or unpublishing the `@moq/libav` npm package or deduplicating `assets/*` out of `@moq/watch` and `@moq/publish` into a separate published package (both are breaking changes handled in [replace-libav-with-kodecs-wasm.md](/quest/0.24/replace-libav-with-kodecs-wasm.md) for `0.24`); dropping Opus, AAC-LC, HE-AAC, or HE-AACv2 WebCodecs fallback support; replacing native browser WebCodecs `AudioEncoder`/`AudioDecoder` when present; touching `@moq/net`.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` `0.23` audit): ✅ split [replace-libav-with-kodecs-wasm.md](/quest/0.24/replace-libav-with-kodecs-wasm.md) so the additive internal fallback swap lands in `0.23.x` immediately (removing 4 MiB of duplicated FFmpeg WASM from `@moq/watch` and `@moq/publish` and closing [#13582](https://github.com/moq-dev/moq/issues/13582) natively, dropping the dead `quest/0.22.0/opus-polyfill-application.md` quest and superseded draft PR [#14137](https://github.com/moq-dev/moq/pull/14137)) while keeping the breaking removal of the published `@moq/libav` package in `0.24` (rejected: pulling the full breaking `@moq/libav` deletion into `0.23.0`; continuing to patch and release `@kixelated/libavjs-webcodecs-polyfill`).

### Upstream readiness (verified)

- `moq-dev/kodecs` already ships both `kodecs-opus` (`0.4.0+`, pure safe Rust Opus encode + decode) and `kodecs-aac` (`0.1.1+`, closed [moq-dev/kodecs#556](https://github.com/moq-dev/kodecs/issues/556) in `#763`/`#776`/`#777` with `wasm32-unknown-unknown` + `+simd128` covering AAC-LC `mp4a.40.2`/`mp4a.67`, HE-AAC `mp4a.40.5`, and HE-AACv2 `mp4a.40.29`).
- `@moq/publish`'s `opusKindDefaults` (`js/publish/src/audio/encoder.ts:1884-1893`) passes `{ application: "voip", signal: "voice" }` for `kind: "voice"` and `{ application: "audio", signal: "music" }` for `kind: "music"`.

### Steps

1. **Build tiny pure-Rust WASM audio codec modules**:
   - Compile `kodecs-opus` (encode + decode) and `kodecs-aac` (decode: AAC-LC + HE-AAC SBR + HE-AACv2 PS) to `wasm32-unknown-unknown` (with `-C opt-level=z` / `wasm-opt -Oz`, zero Emscripten, zero `avformat`/`avfilter`), keeping AAC as a separate lazy-loaded `.wasm` chunk so Opus-only fallback sessions never download AAC.
   - Emit the tiny `.wasm` + worker assets into both `@moq/watch/dist/assets/` and `@moq/publish/dist/assets/` (replacing the 2.02 MiB FFmpeg files in place) so apps copying `node_modules/@moq/watch/assets/*` or `node_modules/@moq/publish/assets/*` with `Watch.assets("/moq/")` / `Publish.assets("/moq/")` (`doc/lib/js/watch.md:287-302`, `doc/lib/js/publish.md:166-181`) keep working seamlessly across `0.23.x` patch upgrades, loaded lazily only when native WebCodecs `AudioEncoder`/`AudioDecoder` or codec support is absent. Deduplicating those assets into one shared published package moves to [replace-libav-with-kodecs-wasm.md](/quest/0.24/replace-libav-with-kodecs-wasm.md) in `0.24` (since `@moq/browser` is private and removing per-package `assets/*` is a breaking self-hosting change).
2. **Thin WebCodecs shim (`js/browser/src/audio-polyfill.ts`)**:
   - Implement the minimal `AudioEncoder`/`AudioDecoder` shim directly over the `kodecs-opus` and `kodecs-aac` WASM exports (supporting `opus` with `OpusHead` extradata plus `opus.application` `"voip"`/`"audio"`/`"lowdelay"`, `opus.frameDuration`, `opus.complexity`, `opus.packetlossperc`, `opus.useinbandfec`, `opus.usedtx`, and tolerating `opus.signal` without rejecting it in `isConfigSupported`; and `mp4a.40.2`, `mp4a.40.02`, `mp4a.40.5`, `mp4a.40.05`, `mp4a.40.29`, `mp4a.67` with `AudioSpecificConfig`), running encode/decode on a worker and returning planar `f32` PCM without `@kixelated/libavjs-webcodecs-polyfill`.
3. **Cut `@moq/browser`, `@moq/watch`, and `@moq/publish` over additively**:
   - Switch `js/browser`, `js/watch`, and `js/publish` off `@moq/libav`, `@kixelated/libavjs-webcodecs-polyfill`, and `js/common/vite-plugin-libav.ts` (preserving `@moq/browser`'s public `assets()` / fallback API surface so `just api-diff --deny` passes in `0.23.x`).
   - Keep `js/libav/` untouched in the workspace as a deprecated/unused package until [replace-libav-with-kodecs-wasm.md](/quest/0.24/replace-libav-with-kodecs-wasm.md) deletes it in `0.24`.
4. **Verify**:
   - Test Opus encode/decode (explicitly verifying `opus.application` `"voip"` vs `"audio"` vs `"lowdelay"` and `opus.signal` acceptance, closing [#13582](https://github.com/moq-dev/moq/issues/13582)) and AAC-LC / HE-AAC (`mp4a.40.5`) / HE-AACv2 (`mp4a.40.29`) / `mp4a.67` decode fallback in headless Chromium/Firefox with native WebCodecs disabled.
   - Record before/after `.wasm` + JS brotli sizes in `sh/size/bundles.ts` and the PR body.
   - Run `just api-diff --deny`, `just js check`, `just js test`, and `just ci`.

Public API: additive / internal implementation swap (keeps `@moq/libav` published until `0.24`; `just api-diff --deny` passes). Wire: none.

## Closes

- [#13582](https://github.com/moq-dev/moq/issues/13582)

## Related

- [Retire and remove published @moq/libav package](/quest/0.24/replace-libav-with-kodecs-wasm.md) - `0.24` breaking deletion of `js/libav/`, `js/common/vite-plugin-libav.ts`, and `@kixelated/libavjs-webcodecs-polyfill`
- [Superseded draft PR #14137](https://github.com/moq-dev/moq/pull/14137) - old `libavjs-webcodecs-polyfill` fix superseded by this quest
