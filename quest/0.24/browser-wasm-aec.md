# [M] Browser Acoustic Echo Cancellation via wasm32 Sonora AEC3 AudioWorklet

## Goal

`@moq/publish` and `@moq/watch` provide deterministic, cross-browser Acoustic Echo Cancellation (AEC3, noise suppression, and AGC2) without relying on `RTCPeerConnection` by running `rs/moq-audio`'s pure-Rust Sonora `aec::Processor` inside a browser `AudioWorklet` compiled with standard Rust `wasm32-unknown-unknown` / `wasm-bindgen` tooling (`+simd128`), wired directly to `@moq/watch`'s `Emitter` far-end render signal, alongside an opt-in browser system-AEC mode (`echoCancellation: "all"`). Verified in Chromium, Firefox, and Safari with a synthetic room-impulse-response (RIR) double-talk test enforcing ERLE and false-barge-in floors. Non-goals: using `rust2-wasm`, parking on `kixel-ai/rattle2`'s WasmGC spike, shipping a standalone `@moq/aec` npm package, or blocking non-AEC Voice AI benchmarks on this quest.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782), superseding the 2026-12-18 `rust2` Phase 2 plan): ✅ retarget browser Wasm Sonora AEC3 onto standard Rust `wasm32-unknown-unknown` / `wasm-bindgen` tooling with opt-in `echoCancellation: "all"`, keeping the exact same Sonora AEC3 engine across native Rust, `moq-ffi` mobile bindings, and browsers without waiting on `rattle2` (rejected: parking behind `kixel-ai/rattle2`'s WasmGC spike [`quest/m14/mir2wasmgc-spike.md`](https://github.com/kixel-ai/rattle2/blob/main/quest/m14/mir2wasmgc-spike.md); dropping `browser-wasm-aec`; standalone `@moq/aec` npm package).

Implementation steps:

- **Compile `moq-audio::aec::Processor` via standard Rust `wasm32-unknown-unknown` + `wasm-bindgen`:**
  - Build a thin `wasm32-unknown-unknown` / `wasm-bindgen` bridge (using `moq-audio` with default pure-Rust features, no `cpal`/`tokio` device dependencies, and `+simd128` + `wasm-opt`) exposing `moq_audio::aec::{Config, Processor, Stats, Stream}` with zero per-quantum heap allocations inside `AudioWorkletGlobalScope`.
  - Initialize the Wasm module synchronously inside `AudioWorkletGlobalScope` (passing a compiled `WebAssembly.Module` or raw bytes from the main thread and avoiding `TextDecoder`/`fetch`/DOM globals unavailable in worklets), and bundle it cleanly inside `@moq/publish`.
- **Far-end reference tap & capture worklet integration (`@moq/watch` + `@moq/publish`):**
  - Expose an opt-in far-end render tap on `@moq/watch` `Emitter` (or shared `AudioContext` worklet bus) delivering 10 ms 48 kHz render reference frames to the AEC worklet in lockstep with playback.
  - Wire the Sonora AEC3 worklet into `@moq/publish`'s audio capture pipeline, with an explicit behavior-oriented config enum choosing between `"builtin"` (Sonora AEC3, default when paired with a far-end tap), `"system"` (`getUserMedia` `echoCancellation: "all"`), and `"off"` (headsets/benchmarks), avoiding target-coupled names like `"wasm"`.
  - Surface live `aec::Stats` (ERLE, delay estimate) through reactive `@moq/signals` outputs matching `js/AGENTS.md`.
- **Synthetic-RIR double-talk verification:**
  - Add an automated browser test (Chromium, Firefox, WebKit) that convolves `@moq/watch`'s far-end speech output through a deterministic room impulse response + speaker-to-mic delay, mixes it with near-end user speech, feeds it into `@moq/publish`, and asserts ERLE gain and near-zero false barge-in triggers.
  - Ensure `moq-dev/bench` `m2`'s RIR-AEC adapter row ([moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8), [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9)) can toggle and verify both raw browser baseline and Wasm Sonora AEC3.

Public API: additive AEC configuration and stats on `@moq/publish` and `@moq/watch`. Wire: none.

## Related

- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - native/mobile FFI exposure of the same Sonora AEC3 engine
- [moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8) - `m2` RIR-AEC benchmark grader
- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` browser MoQ Voice AI adapter
