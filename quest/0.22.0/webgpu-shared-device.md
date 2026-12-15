# [S] Share one pooled WebGPU device across video renderers

## Goal

Unmounting a playing WebGPU `<moq-watch>` element on macOS Chrome never crashes Chrome's GPU process (even under rapid multi-tile churn such as a 25-tile grid replacing 8 tiles/second). `Renderer` instances share one pooled `GPUDevice` per realm (recreated only when `device.lost` fires), and unmounting or closing a renderer closes its owned `VideoFrame`s and unconfigures only its `GPUCanvasContext` without destroying the shared `GPUDevice`.

Non-goals: falling back to Canvas2D by default on macOS Chrome, changing WebGPU shader/presentation behavior, or changing public APIs.

## Plan

Decided 2026-12-14 (maintainer, `/quest-import` of [#11961](https://github.com/moq-dev/moq/issues/11961)): ✅ share one pooled `GPUDevice` across `Renderer` surfaces, closing owned `VideoFrame`s and unconfiguring only the canvas on unmount, recreating the device only on `device.lost` (rejected: per-renderer `GPUDevice` with `queue.onSubmittedWorkDone()`, which still raced and crashed when frames closed after teardown asked; defaulting macOS Chrome to Canvas2D).

Guidance:

1. **Pool the `GPUDevice` in `js/video/src/webgpu.ts`**:
   - Replace per-surface `probe()` device creation with a realm-scoped shared `GPUDevice` holder (coalescing concurrent `probe()` calls so simultaneous tiles share one adapter/device request and one `importExternalTexture` probe).
   - Clear the cached entry only when `device.lost` resolves (or if probing fails), so active renderers recover via their existing `device.lost` loop in `Renderer.#useGpu` and request a shared replacement device without thrashing.
   - Keep `Gpu` owning only per-canvas resources (`#pipeline` / `#sampler` may be shared per device or kept lightweight per surface; `#params` uniform buffer and `#context` stay per-surface, with `Gpu.close()` destroying `#params` and calling `this.#context.unconfigure()`).
2. **Teardown order in `js/video/src/renderer.ts`**:
   - Remove `device.destroy()` / `current.destroy()` across all four renderer branches (`js/video/src/renderer.ts:105, 126, 162, 179`) and update `Renderer.close()`'s doc (`renderer.ts:235`) so closing, unmounting, or aborting a probe stops rendering, closes owned `VideoFrame` clones (both the effect-cloned input frame and `#out.frame`), and closes only its `Gpu` surface (`#params.destroy()` + `context.unconfigure()`).
   - Keep `Renderer` recovery on `device.lost` intact: when the shared device is lost, each live `Gpu` surface closes and acquires the new shared replacement device (or sets `InvalidStateError` if no replacement is available).
3. **Tests & verification**:
   - Update `js/video/src/renderer.test.ts` to assert that multiple `Renderer` instances share one `GPUDevice`, that closing/unmounting a renderer closes owned `VideoFrame`s and unconfigures its canvas without calling `device.destroy()`, and that `device.lost` replaces the pooled device across surviving renderers.
   - Verify on macOS Chrome (`mini` or the Nightly macOS browser lane) by repeatedly mounting and unmounting playing H.264/H.265 `<moq-watch>` tiles with `backend="auto"` and confirming zero GPU process crashes.
   - Because this fixes a GPU-process crash in shipped `0.22.0`, file a `release` backport follow-up quest (naming "the next release", per `/RELEASE.md`) once the fix lands on `main`.

Public API: none. Wire: none.

## Closes

- [#11961](https://github.com/moq-dev/moq/issues/11961)

## Related

- [A nightly macOS lane runs the browser tests in Chrome and Safari](/quest/0.22.0/macos-browser-lane.md) - macOS branded Chrome verification surface
