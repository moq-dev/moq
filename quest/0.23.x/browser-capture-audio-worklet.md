# [M] Batch browser audio capture worklet transfers and move VAD/framing off main

## Goal

Eliminate the 375 Hz real-time-thread structured-clone storm and main-thread FFT/MLP VAD and PCM-joining overhead in `@moq/publish` while preserving the worklet’s separate `AudioContext`, sample rate and platform-specific sink. Start by batching 20 ms (960 samples at 48 kHz) inside `capture-worklet.ts` into a lock-free `SharedArrayBuffer` ring when `crossOriginIsolated` is true (or pooled transferable `Float32Array` buffers passed in the `postMessage` transfer list when it is not), and move `encoder.ts` PCM joining plus `analysis.ts` FFT/MLP VAD off the main thread.

Non-goals: sharing an `AudioContext` with `@moq/watch` playback or changing the direct track processor path; requiring COOP/COEP headers to publish audio; modifying `@moq/watch` playback mixing ([browser-shared-audio-mixer.md](/quest/0.23.x/browser-shared-audio-mixer.md)).

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of [browser-shared-audio-mixer.md](/quest/0.23.x/browser-shared-audio-mixer.md) so `@moq/publish` capture optimization runs completely in parallel with `@moq/watch`'s playback mixer without blocking [browser-audio-tap-and-system-aec.md](/quest/0.23.x/browser-audio-tap-and-system-aec.md) or [browser-wasm-aec.md](/quest/0.23.x/browser-wasm-aec.md).

### Traced baseline

- **Capture context** (`js/publish/src/audio/capture.ts:473-484,624-626`). The worklet uses its own capture sample rate. `silentSinkKeepsTime` requests `sinkId: { type: "none" }` only on Windows and desktop Linux to reduce callback jitter. Other platforms, including macOS and Android, use the default device. Chromium’s silent sink runs too slowly on macOS.
- **375 Hz structured-clone storm & main-thread FFT/MLP on capture (`js/publish/src/audio/capture-worklet.ts:13-14`, `encoder.ts:1410-1426`, `analysis.ts:28-65`)**: `capture-worklet.ts` posts `{ channels, rendered: Date.now() }` **without a transfer list** every 128 samples (375 Hz at 48 kHz), allocating structured clones on the real-time audio thread 375x/s; `encoder.ts` copies into a fresh `joined` `Float32Array` per frame; `analysis.ts` runs a pure-JS 480-point FFT + 25-feature MLP on the main thread every 20 ms.

### Approach

1. Keep capture’s separate `AudioContext` at the selected `sampleRate` and preserve the `silentSinkKeepsTime` guard.
2. **20 ms batched transferable / SAB ring capture (`js/publish/src/audio/capture-worklet.ts`)**: accumulate 20 ms (960 samples at 48 kHz) inside `capture-worklet.ts` into a pre-allocated `SharedArrayBuffer` ring when `globalThis.crossOriginIsolated && typeof SharedArrayBuffer === "function"`, falling back automatically to pooled transferable `Float32Array` buffers passed in the `postMessage` transfer list (zero structured clones on the audio thread and 7.5x fewer wakeups, 375 Hz -> 50 Hz).
3. Move PCM joining and FFT/MLP voice detection into a worker with or without COOP/COEP. Keep Opus DTX disabled. Preserve capture timestamps across silence and end the group at the last passed frame as soon as the voice gate closes (`js/publish/src/audio/encoder.ts:1537-1551`).
4. Test speech, silence and resumed speech on both transfer paths. Check group ends and timestamps and keep the DTX regression test in `encoder.test.ts`. Extend `bench/browser` (`just bench-browser`) capture metrics to report capture IPC messages/sec, audio-thread allocations, main-thread CPU, and underruns both with and without `crossOriginIsolated`, plus `just check`.

Public API: none. Wire: none.

## Related

- [Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring](/quest/0.23.x/browser-shared-audio-mixer.md) - parallel `@moq/watch` playback mixer quest
- [Browser Acoustic Echo Cancellation via wasm32 kodecs-aec AudioWorklet](/quest/0.23.x/browser-wasm-aec.md) - layers `kodecs-aec` onto `@moq/publish`'s capture worklet
