# [M] Browser Acoustic Echo Cancellation via rust2-wasm Sonora AEC3 AudioWorklet

## Goal

`@moq/publish` and `@moq/watch` provide deterministic, cross-browser Acoustic Echo Cancellation (AEC3, noise suppression, and AGC2) without relying on `RTCPeerConnection` by running `rs/moq-audio`'s pure-Rust Sonora `aec::Processor` inside a browser `AudioWorklet` compiled via `kixel-ai/rust2` Phase 2 (`rust2-ffi` `web/` shared `.wasm`, zero `wasm-bindgen`), wired directly to `@moq/watch`'s `Emitter` far-end render signal, alongside an opt-in browser system-AEC mode (`echoCancellation: "all"`). Verified in Chromium, Firefox, and Safari with a synthetic room-impulse-response (RIR) double-talk test enforcing ERLE and false-barge-in floors. Non-goals: reintroducing `wasm-bindgen` or `web-sys`, shipping a throwaway hand-written C-ABI Wasm shim before `rust2` Phase 2, or blocking non-AEC Voice AI benchmarks on this quest.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` on [voice-ai-bench](/quest/0.22.x/voice-ai-bench/README.md)): ✅ ship browser Wasm Sonora AEC3 solely through `kixel-ai/rust2` Phase 2 (`web-media` / `rust2-ffi` `web/` shared `.wasm`) with opt-in `echoCancellation: "all"`, keeping the exact same Sonora AEC3 engine across native Rust, `moq-ffi` mobile bindings, and browsers while honoring the zero-`wasm-bindgen` decision in [rust2-wasm](/quest/0.23/rust2-wasm/README.md) (rejected: hand-written `wasm32` C-ABI AudioWorklet shim in `0.22.x`; browser `<audio>` reference routing only; standalone `@moq/aec` npm package).

Implementation steps:

- **Compile `moq-audio::aec::Processor` via `rust2-ffi` `web/`:**
  - Expose `moq_audio::aec::{Config, Processor, Stats, Stream}` through the `rust2-ffi` `web/` shared `.wasm` module with `+simd128` enabled and zero per-quantum heap allocations inside `AudioWorkletGlobalScope`.
- **Far-end reference tap & capture worklet integration (`@moq/watch` + `@moq/publish`):**
  - Expose an opt-in far-end render tap on `@moq/watch` `Emitter` (or shared `AudioContext` worklet bus) delivering 10 ms 48 kHz render reference frames to the AEC worklet in lockstep with playback.
  - Wire the Sonora AEC3 worklet into `@moq/publish`'s audio capture pipeline, with an explicit behavior-oriented config enum choosing between `"builtin"` (Sonora AEC3, default when paired with a far-end tap), `"system"` (`getUserMedia` `echoCancellation: "all"`), and `"off"` (headsets/benchmarks), avoiding target-coupled names like `"wasm"`.
  - Surface live `aec::Stats` (ERLE, delay estimate) through reactive `@moq/signals` outputs matching `js/AGENTS.md`.
- **Synthetic-RIR double-talk verification:**
  - Add an automated browser test (Chromium, Firefox, WebKit) that convolves `@moq/watch`'s far-end speech output through a deterministic room impulse response + speaker-to-mic delay, mixes it with near-end user speech, feeds it into `@moq/publish`, and asserts ERLE gain and near-zero false barge-in triggers.
  - Ensure `moq-dev/bench` `m2`'s RIR-AEC adapter row ([moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8), [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9)) can toggle and verify both raw browser baseline and Wasm Sonora AEC3.

Public API: additive AEC configuration and stats on `@moq/publish` and `@moq/watch`. Wire: none.

## Waiting

- kixel-ai/rust2: [kixel-ai/rust2#2021](https://github.com/kixel-ai/rust2/issues/2021) lands `AudioWorkletGlobalScope` DSP execution for `moq-audio::aec::Processor` on `rust2-ffi` `web/` shared `.wasm` (Phase 2 `web-media`). Check: [kixel-ai/rust2#2021](https://github.com/kixel-ai/rust2/issues/2021) is closed and the pinned `rust2` revision builds and instantiates `moq-audio` inside an `AudioWorklet`.

## Related

- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - native/mobile FFI exposure of the same Sonora AEC3 engine
- [Retire the JS protocol port on rust2-wasm](/quest/0.23/rust2-wasm/README.md) - Phase 1 `rust2-wasm` cutover and zero-`wasm-bindgen` policy
- [Voice AI benchmark prerequisites and agent turn primitives](/quest/0.22.x/voice-ai-bench/README.md) - non-AEC Voice AI work that proceeds immediately in `0.22.x`
- [moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8) - `m2` RIR-AEC benchmark grader
- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` browser MoQ Voice AI adapter
