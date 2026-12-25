# [M] Browser Acoustic Echo Cancellation via wasm32 Sonora AEC3 AudioWorklet

## Goal

`@moq/publish` and `@moq/watch` provide deterministic, cross-browser Acoustic Echo Cancellation (AEC3, noise suppression, and AGC2) without relying on `RTCPeerConnection` by running `rs/moq-audio`'s pure-Rust Sonora `aec::Processor` inside a browser `AudioWorklet` compiled with standard Rust `wasm32-unknown-unknown` / `wasm-bindgen` tooling (`+simd128`), wired directly to a public played-audio PCM output tap on `@moq/watch`'s `Emitter`, alongside an opt-in browser system-AEC mode (`echoCancellation: "all"`). Verified in Chromium, Firefox, and Safari with a synthetic room-impulse-response (RIR) double-talk test enforcing ERLE and false-barge-in floors. Non-goals: using `rust2-wasm`, parking on `kixel-ai/rattle2`'s WasmGC spike, shipping a standalone `@moq/aec` npm package, or blocking non-AEC Voice AI benchmarks on this quest.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#13782](https://github.com/moq-dev/moq/issues/13782), superseding the 2026-12-18 `rust2` Phase 2 plan): ✅ retarget browser Wasm Sonora AEC3 onto standard Rust `wasm32-unknown-unknown` / `wasm-bindgen` tooling with opt-in `echoCancellation: "all"`, keeping the exact same Sonora AEC3 engine across native Rust, `moq-ffi` mobile bindings, and browsers without waiting on `rattle2` (rejected: parking behind `kixel-ai/rattle2`'s WasmGC spike [`quest/m14/mir2wasmgc-spike.md`](https://github.com/kixel-ai/rattle2/blob/main/quest/m14/mir2wasmgc-spike.md); dropping `browser-wasm-aec`; standalone `@moq/aec` npm package).

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13805](https://github.com/moq-dev/moq/issues/13805)): ✅ fold the public played-audio PCM output tap requirement from `#13805` into this quest (alongside splitting voice turn-end flush into [`/quest/0.22.x/publish-audio-voice-flush.md`](/quest/0.22.x/publish-audio-voice-flush.md), folding Node/Bun headless audio into [`/quest/0.23/agent/js.md`](/quest/0.23/agent/js.md), and dropping codec backend name stats because WebCodecs does not expose which implementation ran), anchored post-gain on `@moq/watch`'s `Emitter` (after its volume/mute/fade `GainNode` at `js/watch/src/audio/emitter.ts:74-80`, complementing pre-gain `player.audio.out.root` at `js/watch/src/audio/decoder.ts:77-80`) with an audio-thread worklet path and a main-thread `Fanout`-style API matching `#11884` layered on top (rejected: keeping `@moq/publish`/`@moq/watch` browser-only without Node/Bun support in the agent quest, or creating a standalone headless audio package).

Implementation steps:

- **Compile `moq-audio::aec::Processor` via standard Rust `wasm32-unknown-unknown` + `wasm-bindgen`:**
  - Build a thin `wasm32-unknown-unknown` / `wasm-bindgen` bridge (using `moq-audio` with default pure-Rust features, no `cpal`/`tokio` device dependencies, and `+simd128` + `wasm-opt`) exposing `moq_audio::aec::{Config, Processor, Stats, Stream}` with zero per-quantum heap allocations inside `AudioWorkletGlobalScope`.
  - Initialize the Wasm module synchronously inside `AudioWorkletGlobalScope` (passing a compiled `WebAssembly.Module` or raw bytes from the main thread and avoiding `TextDecoder`/`fetch`/DOM globals unavailable in worklets), and bundle it cleanly inside `@moq/publish`.
- **Public PCM output tap, far-end reference & capture worklet integration (`@moq/watch` + `@moq/publish`):**
  - Expose an opt-in public post-gain played-audio PCM tap on `@moq/watch`'s `Emitter` (tapped after `Emitter`'s volume/mute/fade `GainNode` at `js/watch/src/audio/emitter.ts:74-80` so it reflects what the speaker actually plays, complementing pre-gain `player.audio.out.root` at `js/watch/src/audio/decoder.ts:77-80`). Provide a two-tier surface:
    1. **Audio-thread path:** a shared `AudioContext` / worklet-side tap node or bus that delivers post-gain 10 ms 48 kHz render-reference frames plus per-quantum render timing and `missing`-sample metadata directly on the audio thread in lockstep with playback, serving both `@moq/publish`'s Sonora AEC3 worklet (sharing the `AudioContext` instead of posting PCM over the main thread) and audio-thread test harnesses (`test/audio-quality`'s `tap-worklet.ts`, `test/interop`'s `gap-worklet.js`, and `moq-dev/bench`'s `adapters/voice-moq-js/page.js:175-188`), allowing the private `Symbol.for("@moq/watch/rendered")` hook (`js/watch/src/audio/render-worklet.ts:7`) to be retired.
    2. **Main-thread API:** a `Fanout`-style played-PCM frames output (matching `#11884`'s owned video frames pattern) layered on top of the audio-thread tap for page code and non-worklet callers.
  - Wire the Sonora AEC3 worklet into `@moq/publish`'s audio capture pipeline, with an explicit behavior-oriented config enum choosing between `"builtin"` (Sonora AEC3, default when paired with a far-end tap), `"system"` (`getUserMedia` `echoCancellation: "all"`), and `"off"` (headsets/benchmarks), avoiding target-coupled names like `"wasm"`.
  - Surface live `aec::Stats` (ERLE, delay estimate) through reactive `@moq/signals` outputs matching `js/AGENTS.md`.
- **Synthetic-RIR double-talk verification:**
  - Add an automated browser test (Chromium, Firefox, WebKit) that convolves `@moq/watch`'s far-end speech output through a deterministic room impulse response + speaker-to-mic delay, mixes it with near-end user speech, feeds it into `@moq/publish`, and asserts ERLE gain and near-zero false barge-in triggers.
  - Ensure `moq-dev/bench` `m2`'s RIR-AEC adapter row ([moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8), [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9)) can toggle and verify both raw browser baseline and Wasm Sonora AEC3.

Public API: additive AEC configuration/stats on `@moq/publish` and public played-audio PCM output tap on `@moq/watch`. Wire: none.

## Closes

- [#13805](https://github.com/moq-dev/moq/issues/13805)

## Related

- [Flush pending audio frames at voice turn end in @moq/publish](/quest/0.22.x/publish-audio-voice-flush.md) - sibling split from `#13805` (voice turn-end flush)
- [Implement the @moq/agent TypeScript package](/quest/0.23/agent/js.md) - sibling split from `#13805` (Node/Bun headless audio support)
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/0.24/mobile-sdk/ffi-surfaces-and-aec.md) - native/mobile FFI exposure of the same Sonora AEC3 engine
- [moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8) - `m2` RIR-AEC benchmark grader
- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` browser MoQ Voice AI adapter
