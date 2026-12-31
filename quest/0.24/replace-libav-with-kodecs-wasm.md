# [S] Retire published @moq/libav and deduplicate audio fallback WASM assets

## Goal

Retire and delete the published `@moq/libav` package (`js/libav/`), `js/common/vite-plugin-libav.ts`, and `@kixelated/libavjs-webcodecs-polyfill` from the workspace and release metadata once [kodecs-wasm-audio-fallback.md](/quest/0.23.x/kodecs-wasm-audio-fallback.md) has already cut `@moq/browser`, `@moq/watch`, and `@moq/publish` over to the pure-Rust `kodecs-opus` + `kodecs-aac` WASM fallback, and deduplicate the per-package fallback `.wasm` assets out of `@moq/watch/dist/assets/` and `@moq/publish/dist/assets/` into one shared published audio-fallback package (updating the documented `Watch.assets(...)` / `Publish.assets(...)` self-hosting layout in the breaking `0.24` cut).

Non-goals: implementing the `kodecs-opus`/`kodecs-aac` WASM fallback itself (owned by [kodecs-wasm-audio-fallback.md](/quest/0.23.x/kodecs-wasm-audio-fallback.md) in `0.23.x`); dropping Opus, AAC-LC, HE-AAC, or HE-AACv2 fallback support; touching `@moq/net`.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ replace `@moq/libav` with pure-Rust `kodecs-opus` + `kodecs-aac` WASM once both exist, rather than keeping FFmpeg/Emscripten, dropping AAC fallback, or adding a third-party AAC crate.

Updated 2026-12-31 (maintainer, `/quest-plan` `0.23` audit): ✅ split the internal fallback swap into [kodecs-wasm-audio-fallback.md](/quest/0.23.x/kodecs-wasm-audio-fallback.md) (`0.23.x`, additive, keeping each package's `assets/*` self-hosting contract intact, closing [#13582](https://github.com/moq-dev/moq/issues/13582), and dropping `quest/0.22.0/opus-polyfill-application.md`), leaving the breaking `@moq/libav` package deletion and single-package WASM asset deduplication here in `0.24` (rejected: pulling the full breaking `@moq/libav` deletion into `0.23.0`; continuing to maintain `@kixelated/libavjs-webcodecs-polyfill` through `0.23`).

### Steps

1. Delete `js/libav/`, `js/common/vite-plugin-libav.ts`, the root `postinstall` build hook (`package.json`), and all `@moq/libav` / `@kixelated/libavjs-webcodecs-polyfill` entries in manifests, `bun.lock`, Nix packaging, CI, and release workflows.
2. Move the shared `kodecs-opus` + `kodecs-aac` `.wasm` fallback artifacts out of both `@moq/watch/dist/assets/` and `@moq/publish/dist/assets/` into one published external audio-fallback npm package (since `@moq/browser` is private) so apps self-hosting via `assets()` copy them once.
3. Update `doc/lib/js/index.md`, `doc/lib/js/watch.md`, `doc/lib/js/publish.md`, `doc/guide/media.md`, `assets()` CSP hosting docs, and add `@moq/libav` to the next cut's retired-names deprecation list (`npm deprecate @moq/libav ...`).
4. Mark the PR title `!`, record the breaking removal of `@moq/libav` and updated `assets()` self-hosting source in PR `## Impact` (for `MIGRATE.md` at the `0.24` cut), and run `just check` and `just ci`.

Public API: breaking in `0.24` (deletes published `@moq/libav` npm package and moves fallback WASM files out of `@moq/watch` and `@moq/publish` `assets/*` into one shared published package). Wire: none.

## Required

- [Replace internal FFmpeg/libav audio fallback with pure-Rust kodecs-opus and kodecs-aac WASM](/quest/0.23.x/kodecs-wasm-audio-fallback.md) - swaps `@moq/browser`, `@moq/watch`, and `@moq/publish` off `@moq/libav` first so this quest cleanly deletes the unused package

## Related

- [#13582](https://github.com/moq-dev/moq/issues/13582) - closed by [kodecs-wasm-audio-fallback.md](/quest/0.23.x/kodecs-wasm-audio-fallback.md)
