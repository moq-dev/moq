# [S] Fix moq-publish WebGPU preview timeout in just test video on macOS

## Goal

Root-cause and fix `<moq-publish>`'s WebGPU preview timeout in `just test video` on macOS Apple Silicon (scoping to Linux only if an upstream Chromium/Metal defect is verified and documented) so the video browser suite passes locally on macOS.

## Plan

Imported 2026-12-17 from [moq-dev/moq#12242](https://github.com/moq-dev/moq/issues/12242).

Symptom on macOS Apple Silicon (`mini`):
- `just test video` fails `<moq-publish> swaps its canvas when the GPU is lost and keeps previewing through Canvas2D` with `error: evaluate: Error: timed out waiting for the WebGPU preview` because the 3x3 grid sampled by `checkElement` in `test/video/src/main.ts` stays all black before GPU loss is triggered. The other 11 cases pass (including the direct watch WebGPU renderer test), and Linux CI passes.

Guidance:

1. Investigate Chromium's Linux-oriented Vulkan/SwiftShader launch flags in `test/video/renderer.browser.ts:29-37` (`--enable-features=Vulkan`, `--use-vulkan=swiftshader`, `--use-gl=angle`, `--use-angle=swiftshader`) on Apple Silicon macOS first, along with fake-camera (`--use-fake-device-for-media-stream`) WebGPU import / canvas readback behavior on Metal vs ANGLE/SwiftShader.
2. Fix the harness flags or renderer/preview path so all 12 tests in `just test video` pass cleanly on both macOS Apple Silicon and Linux (never mask the failure with retries, sleeps, or looser pixel checks).
3. Only scope the case to Linux if investigation proves and documents an unfixable upstream Chromium/Metal bug (citing the minimal repro and upstream issue).

Public API: none. Wire: none.

## Hosts

- macos - reproduces on Apple Silicon macOS (`just test video`)

## Closes

- [#12242](https://github.com/moq-dev/moq/issues/12242)
