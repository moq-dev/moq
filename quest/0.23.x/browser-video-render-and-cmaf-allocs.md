# [S] Eliminate per-frame browser video render, WebGPU, and CMAF decode allocations

## Goal

Eliminate avoidable per-frame JS allocations and redundant GPU submissions on the browser video hot path (`js/browser/src/video/{renderer.ts,webgpu.ts}`, `js/hang/src/cmaf/decode.ts`): stop rebuilding a child reactive `Effect` subtree and calling `VideoFrame.clone()` twice per frame, cache the WebGPU bind-group layout and dirty-track uniform uploads with batched per-vsync multi-tile submits, and decode CMAF box FourCCs as packed `u32` integers on a reused `DataView` instead of `String.fromCharCode(...subarray)`.

Non-goals: moving WebCodecs decode and `OffscreenCanvas` rendering off the main thread into a Worker (split into parallel [browser-video-off-main-worker.md](/quest/0.24/browser-video-off-main-worker.md)); changing published `@moq/browser` or `@moq/hang` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ split surgical zero-allocation browser render/WebGPU/CMAF fixes (`0.23.x`, `[S]`) from the larger off-main Worker + `OffscreenCanvas` migration (`0.24`, `[M]`) so the allocation and GPU-submit wins land immediately without blocking.

### Verified baseline

- `js/browser/src/video/renderer.ts:104-108, 250-255`: rebuilds a child reactive `Effect` (`effect.run((draw) => this.#runRender(draw, frame))`) and calls `frame.clone()` twice on every single video frame (30–60 Hz × N tiles).
- `js/browser/src/video/webgpu.ts:200-237`: every frame allocates `[...x, 0, ...y, 0, interlaced, 0, 0, 0]` + `new Float32Array(...)` and calls `queue.writeBuffer` even when transforms are unchanged, calls `this.#pipeline.getBindGroupLayout(0)` on every frame, and issues one `device.queue.submit` per tile instead of batching tile draws per animation frame.
- `js/hang/src/cmaf/decode.ts:23-49`: `boxes()` creates `new DataView` + `String.fromCharCode(...data.subarray(offset + 4, offset + 8))` (allocating a `Uint8Array` view, argument spread, JS string, and `Box` object) for every box on every CMAF fragment.

### Physics floor & approach

- **Hardware floor**: At 60 fps (16.67 ms vsync budget) across 16 tiles, steady-state JS per-frame render overhead should be <0.5 ms/frame total with 0 reactive `Effect` teardowns, 0 unnecessary `VideoFrame.clone()` calls, 0 uniform buffer uploads when transforms are static, 1 batched `queue.submit` per shared WebGPU device per vsync, and 0 string/subarray allocations during CMAF box scanning.
- **Implementation**:
  1. **`js/browser/src/video/renderer.ts`**: bind render subscriptions once outside the per-frame draw loop and pass/consume the current `VideoFrame` without per-frame child `Effect` reconstruction or double `clone()` (preserving safe ownership/close on teardown and rapid frame replacement).
  2. **`js/browser/src/video/webgpu.ts`**: cache `getBindGroupLayout(0)` at pipeline creation, pre-allocate one reusable `Float32Array` uniform scratch buffer written only when transform/interlace parameters change, and batch multi-tile command buffers into one `queue.submit()` per frame when tiles share a WebGPU device.
  3. **`js/hang/src/cmaf/decode.ts`**: compare packed 32-bit big-endian FourCC constants (`0x6d6f6f66` for `moof`, etc.) on one reused `DataView` with zero per-box string/subarray allocation (benchmarking via `just gh nightly js` / `js/hang` CMAF bench).
  4. **Verify**: measure before/after JS frame time, GC/allocation rate, and CMAF parse ops/s via `just bench-browser origin/main --scenarios cmaf,media`, `just js fast browser`, `just js fast hang`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Move browser WebCodecs video decode and OffscreenCanvas render off the main thread](/quest/0.24/browser-video-off-main-worker.md) - off-main-thread Worker architecture for multi-tile video
- [Measure and gate browser glass-to-glass latency in bench/browser](/quest/0.23.x/glass-to-glass-latency-browser.md) - browser glass-to-glass latency breakdown and gate
