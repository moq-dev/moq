# [M] Move browser WebCodecs video decode and OffscreenCanvas render off the main thread

## Goal

Move `@moq/watch` WebCodecs `VideoDecoder`, CMAF parsing, jitter pacing, and `@moq/browser` WebGPU/Canvas2D presentation onto a dedicated Worker using `OffscreenCanvas` (with clean fallback only when a caller supplies a non-transferable canvas), pushing main-thread video work for 16+ simultaneous 60 fps tiles to the hardware floor (<1 ms/frame main-thread time within the 16.67 ms vsync budget, zero UI/input jank during high-bitrate playback).

Non-goals: per-frame WebGPU/renderer/CMAF allocation fixes (split into parallel [browser-video-render-and-cmaf-allocs.md](/quest/0.23.x/browser-video-render-and-cmaf-allocs.md)); browser audio worklet/mixer (owned by [browser-shared-audio-mixer.md](/quest/0.23.x/browser-shared-audio-mixer.md) and [browser-capture-audio-worklet.md](/quest/0.23.x/browser-capture-audio-worklet.md)).

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ plan an off-main-thread video decode + `OffscreenCanvas` render Worker in `0.24` so multi-tile calls/rooms are never bottlenecked by the browser UI thread.

### Verified baseline

- `js/watch/src/video/decoder.ts` and `js/browser/src/video/renderer.ts` currently run all WebCodecs `VideoDecoder` callbacks, CMAF parsing, jitter scheduling, and WebGPU/Canvas2D draw calls on the browser main thread for every active tile (explicitly left out of `browser-shared-audio-mixer.md:7`).
- Under 16+ active tiles (or DOM/UI interaction), main-thread layout/GC pauses directly stall video frame submission and increase glass-to-glass tail latency (p99).

### Physics floor & approach

- **Hardware floor**: Main-thread cost for steady-state multi-tile video playback should be ~0 ms/frame (control messages only on resize/visibility/track switch; zero per-frame main-thread copies or `postMessage` hops), leaving the full 16.67 ms (60 Hz) / 8.33 ms (120 Hz) vsync budget free for UI and preventing UI stalls from delaying `VideoDecoder` or presentation.
- **Implementation**:
  1. Transfer `HTMLCanvasElement.transferControlToOffscreen()` to a shared video render/decode Worker (one shared Worker managing tiles on one shared WebGPU device where supported, avoiding N× WebGPU device/Worker RAM overhead).
  2. Route incoming MoQ video group streams (or transferred `WebTransport` / `ReadableStream` / shared ring chunks) straight to the Worker so CMAF decode, `VideoDecoder`, jitter pacing, and `requestAnimationFrame` presentation happen completely off the main thread.
  3. Guarantee idempotent teardown (`close()` / canvas detach / tile removal) with zero leaked `VideoFrame`s, GPU textures, or stranded Worker promises (`AGENTS.md` terminal paths).
  4. **Verify**: add a 16-tile multi-stream scenario to `bench/browser` measuring paired before/after main-thread long-task ms, p50/p99 glass-to-glass latency, and dropped frames under simulated main-thread DOM load; run `just bench-browser origin/main --scenarios media`, `just js fast watch`, `just js fast browser`, and `just ci`.

Public API: additive opt-in or transparent internal Worker mode when `OffscreenCanvas` is supported. Wire: none.

## Related

- [Eliminate per-frame browser video render, WebGPU, and CMAF decode allocations](/quest/0.23.x/browser-video-render-and-cmaf-allocs.md) - prerequisite zero-alloc WebGPU and CMAF cleanup
- [Measure and gate browser glass-to-glass latency in bench/browser](/quest/0.23.x/glass-to-glass-latency-browser.md) - glass-to-glass latency harness and physics-floor target
- [Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring](/quest/0.23.x/browser-shared-audio-mixer.md) - audio off-main counterpart
