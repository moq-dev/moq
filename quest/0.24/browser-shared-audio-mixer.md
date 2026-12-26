# [L] Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring

## Goal

Eliminate per-player `AudioContext` multiplication, 250-375 Hz `MessagePort` IPC / real-time-thread structured-clone storms, and main-thread FFT/MLP VAD work in `@moq/watch` and `@moq/publish` by introducing: (1) one refcounted page-singleton playback `AudioContext` for `@moq/watch` hosting a single multi-track mixer `AudioWorkletNode` (lazily attaching a per-stream `AudioNode` tap only when a caller reads `Audio.Decoder.out.root`, keeping the public API backwards-compatible and leaving `@moq/publish` capture on its own silent-sink `AudioContext`), (2) optional lock-free `SharedArrayBuffer` PCM + atomic playhead/clock rings per track when `crossOriginIsolated` is true with automatic 20 ms batched transferable fallback over `MessageChannel` when it is not (keeping `AudioContext` and the mixer `AudioWorkletNode` on the main thread so playback works without COOP/COEP headers), and (3) 20 ms batched transferable capture + off-main VAD/framing in `@moq/publish`.

Non-goals: sharing an `AudioContext` between `@moq/watch` playback and `@moq/publish` capture (capture requires its own sample rate and `sinkId: { type: "none" }` per `js/publish/src/audio/capture.ts:296-308`); requiring COOP/COEP headers to play or publish audio; breaking `Audio.Decoder.out.context` or `Audio.Decoder.out.root` for existing callers; moving video decoding/rendering off main.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ use a shared singleton playback `AudioContext` + single multi-track mixer `AudioWorkletNode` in `@moq/watch` with a lazy per-stream `AudioNode` tap only when `out.root` is read, keeping the change additive and preserving no-COOP/COEP `MessageChannel` transport on main (rejected: keeping 1 `AudioWorkletNode` per decoder with *N* worklet callbacks; breaking `out.root` in `0.23`).

### Traced baseline

- **N playback `AudioContext`s per page (`js/watch/src/audio/decoder.ts:507-535`)**: Every `Audio.Decoder` constructs its own `new AudioContext({ latencyHint: "interactive" })` and loads its own `AudioWorklet`. A 16-person `@moq/room` spawns 16 real-time OS audio threads/mixers and hits browser `AudioContext` limits.
- **250 IPC crossings/sec per remote speaker (`js/watch/src/audio/render-worklet.ts:70-92`, `buffer.ts:436-455, 550-596`, `decoder.ts:1353-1384`)**: Each remote stream emits 75 Hz `state` messages (every 5 quanta = 13.3 ms), triggering 75 Hz `clock` replies, plus 50 Hz `received` and 50 Hz `data` messages after fresh `Float32Array` allocation + `AudioData.copyTo` + `Browser.remix` (= 4,000 IPC/s in a 16-person room). Keeping `AudioContext` and the worklet on main and routing PCM over a `MessageChannel` ensures playback works without COOP/COEP; this quest layers optional SAB rings on top when `crossOriginIsolated` is true and batches/pools the `MessageChannel` fallback when it is not.
- **Capture context constraint (`js/publish/src/audio/capture.ts:296-308`)**: Capture intentionally runs on its own `AudioContext` configured with the capture's `sampleRate` and `sinkId: { type: "none" }` to avoid Chromium/PipeWire device jitter, so playback and capture must never share one `AudioContext`.
- **375 Hz structured-clone storm & main-thread FFT/MLP on capture (`js/publish/src/audio/capture-worklet.ts:13-14`, `encoder.ts:1287-1297`, `analysis.ts:28-65`)**: `capture-worklet.ts` posts `{ channels, rendered: Date.now() }` **without a transfer list** every 128 samples (375 Hz at 48 kHz), allocating structured clones on the real-time audio thread 375x/s; `encoder.ts` copies into a fresh `joined` `Float32Array` per frame; `analysis.ts` runs a pure-JS 480-point FFT + 25-feature MLP on the main thread every 20 ms.

### Approach

1. **Page-singleton refcounted playback `AudioContext` & multi-track mixer `AudioWorkletNode` (`@moq/watch`)**:
   - Store the refcounted playback `AudioContext` singleton on `globalThis[Symbol.for("@moq/watch/audio-context")]` (matching `js/browser/src/libav.ts:12`, so multiple bundled copies share one instance) and keep it scoped strictly to `@moq/watch` playback; close it cleanly when the last playback consumer releases it.
   - Mix all active `Audio.Decoder` tracks inside one `AudioWorkletNode` with per-track linear gain/mute ramps inside the worklet (used by `Emitter` by default, eliminating *N* `AudioWorkletNode`s and *N* `GainNode`s).
   - Add a transparent soft-knee master limiter on the shared mixer output stage before `AudioContext.destination`: `<moq-watch>` rejects `volume > 1` (`js/watch/src/element.ts:48-50, 679-683`), but summing multiple concurrent peers can still exceed full scale, and [moq-dev/hang.live#253](https://github.com/moq-dev/hang.live/issues/253) tracks >100% per-peer gain.
   - Expose a post-limiter, post-gain reference-tap hook on the mixer worklet that streams played PCM into a lock-free `SharedArrayBuffer` ring when `crossOriginIsolated` is true (with a pooled transferable `MessageChannel` fallback when it is not) so [`browser-wasm-aec.md`](/quest/0.24/browser-wasm-aec.md) can feed `@moq/publish`'s capture/AEC worklet without sharing the playback `AudioContext`.
   - Keep `Audio.Decoder.out.context` pointing to the shared playback singleton. Only materialize a dedicated per-stream output/tap `AudioNode` (e.g. multi-output channel tap or dedicated node) when an external subscriber observes `out.root` (preserving custom per-stream Web Audio visualizers/graphs with zero cost when unused).
2. **Optional lock-free `SharedArrayBuffer` ring + batched transferable `MessageChannel` fallback**:
   - When `globalThis.crossOriginIsolated && typeof SharedArrayBuffer === "function"`, back each track's PCM queue and playhead/clock/telemetry counters with a pre-allocated `SharedArrayBuffer` ring (written via `Atomics.store`/`Atomics.load`, zero `postMessage` and zero per-frame `Float32Array` GC). Compatible with future worker-driven decoders writing directly into the SAB while the single main-thread mixer worklet reads it.
   - When `SharedArrayBuffer` is unavailable (no COOP/COEP), fall back automatically to a pooled transferable `ArrayBuffer` ring batched at 20 ms cadence over `MessageChannel` (recycling returned buffers instead of allocating fresh `Float32Array`s per frame and lowering telemetry cadence).
3. **Capture batching & off-main VAD/framing (`@moq/publish`, own silent-sink context preserved)**:
   - Keep `@moq/publish`'s capture on its own `sampleRate` + `sinkId: { type: "none" }` `AudioContext`.
   - Accumulate 20 ms (960 samples at 48 kHz) inside `capture-worklet.ts` into a SAB ring (or pooled transferable `Float32Array` buffers passed in the `postMessage` transfer list: zero structured clones on the audio thread and 7.5x fewer wakeups, 375 Hz -> 50 Hz).
   - Move `encoder.ts` PCM joining + `analysis.ts` FFT/MLP VAD into a worker (or skip the JS FFT/MLP when WebCodecs native Opus DTX handles silence detection).
4. **Verify**: Extend `bench/browser` (`just bench-browser`) with a 16-participant audio fanout + capture scenario measuring audio thread count, IPC messages/sec, GC/heap allocations, and underruns both with and without `crossOriginIsolated`, plus `just check`.

Public API: additive/backwards-compatible (`Audio.Decoder.out.context` returns the shared playback singleton; `out.root` remains available lazily). Wire: none.

## Related

- [#14139](https://github.com/moq-dev/moq/issues/14139) - reference-tap hook for independent-context AEC and browser master soft-knee limiter
- [Browser Acoustic Echo Cancellation via wasm32 kodecs-aec AudioWorklet](/quest/0.24/browser-wasm-aec.md) - consumes the post-limiter reference tap over SAB ring / `MessageChannel`
- [Lookahead limiter on native playback mixer](/quest/0.22.x/playback-mixer-limiter.md) - native playback mixer counterpart
- [moq-dev/hang.live#253](https://github.com/moq-dev/hang.live/issues/253) - per-peer >100% gain boost in hang.live
