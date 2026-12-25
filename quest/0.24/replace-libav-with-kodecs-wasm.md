# [L] Replace @moq/libav with pure-Rust kodecs-opus and kodecs-aac WASM

## Goal

Retire and remove the published 2.02 MiB FFmpeg-9.0/Emscripten `@moq/libav` package (`js/libav`), `@kixelated/libavjs-webcodecs-polyfill`, and `js/common/vite-plugin-libav.ts` (which duplicates those 2.02 MiB into both `@moq/watch/dist/assets/` and `@moq/publish/dist/assets/`), replacing the WebCodecs audio fallback with tiny pure-Rust `kodecs-opus` + lazy-loaded `kodecs-aac` (covering AAC-LC `mp4a.40.2`, HE-AAC `mp4a.40.5`, HE-AACv2 `mp4a.40.29`, and `mp4a.67` parity) `wasm32` modules shipped once as an external opt-in package (~10x smaller, zero FFmpeg, zero Emscripten).

Non-goals: dropping Opus, AAC-LC, HE-AAC, or HE-AACv2 WebCodecs fallback support; replacing native browser WebCodecs `AudioEncoder`/`AudioDecoder` when present; touching hand-written `js/net` (tracked separately in [audit-cost](/quest/0.24/audit-cost.md) after [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782) retired `rust2-wasm`).

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ file `kodecs-aac` in `moq-dev/kodecs` ([moq-dev/kodecs#556](https://github.com/moq-dev/kodecs/issues/556)) and replace `@moq/libav` with pure-Rust `kodecs-opus` + `kodecs-aac` WASM once both exist, rather than keeping FFmpeg/Emscripten, dropping AAC fallback, or adding a third-party AAC crate (rejected: `symphonia-codec-aac` fallback; dropping AAC fallback completely).

### Measured baseline (2026-12-25)

- `@moq/libav` Nix package (`/nix/store/*-moq-libav-0.22.0/`): **2,084,709 B (2.02 MiB)** (`libav-6.10.9.0-opus-aac-af.wasm.wasm` `1,769,215 B` + `.wasm.mjs` `287,085 B` + `.mjs` `28,409 B`), compiled from FFmpeg 9.0 with `avformat`, `format-ogg`, `format-webm`, `avfilter`, `swresample`, `audio-filters`, and `emfiberthreads` (`js/libav/package.nix:30-42`).
- `js/common/vite-plugin-libav.ts:25-30` emits `.wasm` + `.wasm.mjs` into **both** `@moq/watch/dist/assets/` and `@moq/publish/dist/assets/` (2x duplication), and `voice-moq-js/page.js` carries an additional `128,476 B` of JS polyfill glue (`@kixelated/libavjs-webcodecs-polyfill` `93,902 B` + `@moq/libav` `34,574 B`).
- `moq-dev/kodecs` already ships `kodecs-opus 0.3.0` (`#![forbid(unsafe_code)]`, pure safe Rust Opus encoder + decoder, only dependency `thiserror = "2"`, verified against RFC 8251 vectors).
- Existing fallback coverage (`js/browser/src/libav.ts:61-66` and `js/browser/src/libav.test.ts:72`) routes every codec `Catalog.Aac.objectType` recognizes, including AAC-LC (`mp4a.40.2`, `mp4a.67`), HE-AAC (`mp4a.40.5`, SBR), and HE-AACv2 (`mp4a.40.29`, PS).

### Approach

1. **Build tiny pure-Rust WASM audio codecs**: Compile `kodecs-opus` (encode + decode) and `kodecs-aac` (decode: AAC-LC + HE-AAC SBR + HE-AACv2 PS) to `wasm32` (with `-C opt-level=z` / `wasm-opt -Oz`, zero Emscripten, zero `avformat`/`avfilter`), keeping AAC as a separate lazy-loaded `.wasm` chunk so Opus-only fallback sessions never download AAC.
2. **Thin WebCodecs shim (`@moq/browser/src/audio-polyfill.ts`)**: Implement the minimal `AudioEncoder`/`AudioDecoder` shim directly over the `kodecs-opus` and `kodecs-aac` WASM exports (supporting `opus` with `OpusHead` extradata and `mp4a.40.2`, `mp4a.40.5`, `mp4a.40.29`, `mp4a.67` with `AudioSpecificConfig`, plus `opus.application`/`opus.signal` to match [moq-dev/moq#13582](https://github.com/moq-dev/moq/issues/13582)), running decode/encode on a worker and returning planar `f32` PCM without `@kixelated/libavjs-webcodecs-polyfill`.
3. **Ship once and document breaking retirement**: Remove `js/libav/`, `js/common/vite-plugin-libav.ts`, and `@kixelated/libavjs-webcodecs-polyfill` from `js/browser`, `js/watch`, and `js/publish`. Ship the tiny `.wasm` artifacts once in one external audio-fallback package (loaded lazily only when native WebCodecs `AudioEncoder`/`AudioDecoder` or codec support is absent). Update `MIGRATE.md`, `doc/lib/js/index.md`, `doc/guide/media.md`, `assets()` CSP hosting docs, and release metadata for the breaking removal of published `@moq/libav`.
4. **Verify**: Test Opus encode/decode and AAC-LC / HE-AAC (`mp4a.40.5`) / HE-AACv2 (`mp4a.40.29`) / `mp4a.67` decode fallback in headless Chromium/Firefox (forcing fallback with native WebCodecs disabled, keeping `js/browser/src/libav.test.ts` codec assertions green), record before/after `.wasm` + JS brotli sizes, and run `just check`.

Public API: breaking in `0.24` (retires published `@moq/libav` package and replaces it with the single pure-Rust audio WASM fallback package; requires `MIGRATE.md`, docs, and release-metadata updates). Wire: none.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#556](https://github.com/moq-dev/kodecs/issues/556) (`kodecs-aac`: pure-Rust `wasm32`-compatible AAC-LC + HE-AAC SBR + HE-AACv2 PS decoder) lands and is consumable alongside `kodecs-opus`.

## Related

- [#13582](https://github.com/moq-dev/moq/issues/13582) - `opus.application` / `opus.signal` fallback parity (owned by [opus-polyfill-application](/quest/0.22.0/opus-polyfill-application.md) on `@moq/libav` until this replaces it)
- [Lazy-load WebGPU/Player pipelines and add tree-shakeable @moq/watch subpaths](/quest/0.22.x/watch-lazy-subpaths.md) - trims JS-side eager media/video imports alongside this WASM cut
- [audit-cost](/quest/0.24/audit-cost.md) - tracks overall JS/WASM bundle budgets including `js/net`
