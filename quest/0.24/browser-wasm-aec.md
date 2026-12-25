# [M] Browser Acoustic Echo Cancellation via wasm32 kodecs-aec AudioWorklet

## Goal

`@moq/publish` provides deterministic, cross-browser `"builtin"` Acoustic Echo Cancellation (AEC3, noise suppression, and AGC2) without relying on `RTCPeerConnection` by running `moq-dev/kodecs`'s native-Rattle `kodecs-aec` inside a browser `AudioWorklet` (`wasm32` `+simd128`), consuming the cross-context played-audio reference tap from [`browser-audio-tap-and-system-aec.md`](/quest/0.24/browser-audio-tap-and-system-aec.md) with drift-tolerant delay estimation. Verified in Chromium, Firefox, and Safari with a synthetic room-impulse-response (RIR) double-talk test enforcing ERLE and false-barge-in floors. Non-goals: shipping a throwaway `sonora` `wasm-bindgen` bridge, sharing one `AudioContext` between playback and capture, shipping browser Opus in-band FEC, adding browser Opus PLC before [`replace-libav-with-kodecs-wasm.md`](/quest/0.24/replace-libav-with-kodecs-wasm.md) lands, shipping a standalone `@moq/aec` npm package, or blocking non-AEC Voice AI benchmarks on this quest.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14139](https://github.com/moq-dev/moq/issues/14139), superseding the earlier `sonora` `wasm-bindgen` plan following [moq-dev/bench#182](https://github.com/moq-dev/bench/pull/182)):

1. ✅ **Retarget browser WASM AEC onto `kodecs-aec`** ([moq-dev/kodecs#582](https://github.com/moq-dev/kodecs/issues/582)) instead of building a throwaway `sonora` `wasm-bindgen` wrapper. Split the unblocked played-audio PCM tap (`@moq/watch`) and `echoCancellation: "all"` system-AEC mode (`@moq/publish`) into [`browser-audio-tap-and-system-aec.md`](/quest/0.24/browser-audio-tap-and-system-aec.md) so `## Waiting` here blocks only the `kodecs-aec` integration.
2. ✅ **Resolve the `AudioContext` conflict with [`browser-shared-audio-mixer.md`](/quest/0.24/browser-shared-audio-mixer.md)**: playback and capture never share an `AudioContext` because capture needs its own `sampleRate` and `sinkId: { type: "none" }` (`js/publish/src/audio/capture.ts:408-431`) and Chromium desktop captures via `MediaStreamTrackProcessor` (`js/publish/src/audio/capture.ts:244-250, 313-405`). Consume the post-gain played-audio reference bridged over a lock-free `SharedArrayBuffer` ring when `crossOriginIsolated` is true (with a pooled transferable `MessageChannel` fallback when it is not), and run drift-tolerant delay estimation because playback and capture run on independent clocks.
3. ✅ **Drop browser Opus in-band FEC and hold browser Opus PLC**: 100 ms reliable groups (`Container.JOIN` in `js/hang/src/container/track.ts:29`) lose whole groups rather than single packets, so in-band FEC rarely helps, and `@moq/watch` already marks holes (`js/watch/src/audio/ring-buffer.ts:273-278`) and fades around them (`js/watch/src/audio/renderer.ts:68-74`). Hold browser Opus PLC until [`replace-libav-with-kodecs-wasm.md`](/quest/0.24/replace-libav-with-kodecs-wasm.md) lands `kodecs-opus` WASM.

Implementation steps:

- **Integrate `kodecs-aec` WASM inside `@moq/publish`'s capture/AEC worklet:**
  - Load `kodecs-aec` (`wasm32` `+simd128`) synchronously inside `AudioWorkletGlobalScope` (passing a compiled `WebAssembly.Module` or raw bytes from the main thread, zero per-quantum heap allocations, and no `TextDecoder`/`fetch`/DOM globals), bundled cleanly inside `@moq/publish`.
  - Feed the bridged far-end reference ring from [`browser-audio-tap-and-system-aec.md`](/quest/0.24/browser-audio-tap-and-system-aec.md) and near-end capture (whether from `capture-worklet.ts` or Chromium's `MediaStreamTrackProcessor` path in `js/publish/src/audio/capture.ts:244-250, 313-405`) into `kodecs-aec` with drift-tolerant delay estimation across the independent playback and capture clocks.
  - Enable `"builtin"` (default when paired with a far-end tap) on `@moq/publish`'s AEC config enum and surface live AEC stats (ERLE, delay estimate) through reactive `@moq/signals` outputs matching `js/AGENTS.md`.
- **Synthetic-RIR double-talk verification:**
  - Add an automated browser test (Chromium, Firefox, WebKit) that convolves `@moq/watch`'s far-end speech output through a deterministic room impulse response + speaker-to-mic delay, mixes it with near-end user speech, feeds it into `@moq/publish`, and asserts ERLE gain and near-zero false barge-in triggers.
  - Ensure `moq-dev/bench` `m2`'s RIR-AEC adapter row ([moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8), [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9)) can toggle and verify both raw browser baseline and Wasm `kodecs-aec`.

Public API: additive `"builtin"` AEC mode and reactive AEC stats on `@moq/publish`. Wire: none.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#582](https://github.com/moq-dev/kodecs/issues/582) (native-Rattle `kodecs-aec` providing AEC3, NS, AGC2, and soft-knee limiter for `wasm32`) lands and is consumable in `@moq/publish`.

## Required

- [Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring](/quest/0.24/browser-shared-audio-mixer.md) - supplies the shared playback mixer reference-tap hook (SAB ring / `MessageChannel` fallback)
- [Public played-audio PCM output tap and system AEC mode](/quest/0.24/browser-audio-tap-and-system-aec.md) - exposes the public post-gain reference tap and `@moq/publish` AEC config surface

## Closes

- [#14139](https://github.com/moq-dev/moq/issues/14139)

## Related

- [Replace @moq/libav with pure-Rust kodecs-opus and kodecs-aac WASM](/quest/0.24/replace-libav-with-kodecs-wasm.md) - prerequisite before revisiting browser Opus PLC
- [Lookahead limiter on native playback mixer](/quest/0.22.x/playback-mixer-limiter.md) - native playback mixer limiter split from `#14139`
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - native/mobile FFI exposure of the AEC engine
- [moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8) - `m2` RIR-AEC benchmark grader
- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` browser MoQ Voice AI adapter
- [moq-dev/bench#182](https://github.com/moq-dev/bench/pull/182) - rejected `sonora` `wasm-bindgen` stopgap in favor of `kodecs-aec`
