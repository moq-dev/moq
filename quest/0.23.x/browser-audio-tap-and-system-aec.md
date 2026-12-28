# [S] Public played-audio PCM output tap and system AEC mode

## Goal

Expose an opt-in public post-gain played-audio PCM output tap on `@moq/watch`'s `Emitter` (backed by the shared playback mixer's reference-tap hook in [`browser-shared-audio-mixer.md`](/quest/0.23.x/browser-shared-audio-mixer.md), retiring the private `Symbol.for("@moq/watch/rendered")` hook) and add the behavior-oriented AEC configuration enum (`"system"` for `getUserMedia` `echoCancellation: "all"`, `"off"`, ready for `"builtin"` in [`browser-wasm-aec.md`](/quest/0.23.x/browser-wasm-aec.md)) on `@moq/publish`, without waiting on `kodecs-aec` ([moq-dev/kodecs#582](https://github.com/moq-dev/kodecs/issues/582)).

Non-goals: bundling or running `kodecs-aec` WASM (owned by [`browser-wasm-aec.md`](/quest/0.23.x/browser-wasm-aec.md)); sharing an `AudioContext` between playback and capture; shipping a standalone `@moq/aec` npm package.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13805](https://github.com/moq-dev/moq/issues/13805)): ✅ fold the public played-audio PCM output tap requirement from `#13805` into `@moq/watch` (anchored post-gain on `Emitter`, complementing pre-gain `player.audio.out.root` at `js/watch/src/audio/decoder.ts:77-80`) with an audio-thread worklet path and a main-thread `Fanout`-style API matching `#11884` layered on top.

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14139](https://github.com/moq-dev/moq/issues/14139)): ✅ keep the played-audio PCM tap and `echoCancellation: "all"` system-AEC mode separable and unblocked while `kodecs-aec` ([moq-dev/kodecs#582](https://github.com/moq-dev/kodecs/issues/582)) is in flight, and bridge the audio-thread reference over a `SharedArrayBuffer` ring (with pooled transferable `MessageChannel` fallback) instead of sharing one `AudioContext` between playback and capture.

### 1. Public post-gain played-audio PCM output tap (`@moq/watch`)

- Expose an opt-in public post-gain, post-limiter played-audio PCM tap on `@moq/watch`'s `Emitter` with a two-tier surface:
  1. **Audio-thread reference bridge:** consume the reference-tap hook from [`browser-shared-audio-mixer.md`](/quest/0.23.x/browser-shared-audio-mixer.md) delivering post-gain 10 ms 48 kHz render-reference frames plus per-quantum render timing and `missing`-sample metadata over a lock-free `SharedArrayBuffer` ring when `crossOriginIsolated` is true (or a pooled transferable `MessageChannel` fallback when it is not), serving both `@moq/publish`'s future AEC worklet and audio-thread test harnesses (`test/audio-quality`'s `tap-worklet.ts`, `test/interop`'s `gap-worklet.js`, and `moq-dev/bench`'s `adapters/voice-moq-js/page.js:175-188`), allowing the private `Symbol.for("@moq/watch/rendered")` hook (`js/watch/src/audio/render-worklet.ts:7`) to be retired.
  2. **Main-thread API:** layer a `Fanout`-style played-PCM frames output (matching `#11884`'s owned video frames pattern) on top of the audio-thread tap for page code and non-worklet callers.

### 2. System AEC config surface (`@moq/publish`)

- Add a behavior-oriented AEC config option on `@moq/publish` supporting `"system"` (`getUserMedia` `echoCancellation: "all"`) and `"off"` (headsets/benchmarks), structured cleanly for `"builtin"` (`kodecs-aec`) to slot in when [`browser-wasm-aec.md`](/quest/0.23.x/browser-wasm-aec.md) lands, avoiding target-coupled names like `"wasm"`.

### 3. Verification

- Add unit and browser tests verifying post-gain PCM tap delivery (both `SharedArrayBuffer` and `MessageChannel` fallback paths), retirement of `Symbol.for("@moq/watch/rendered")`, and `"system"` / `"off"` capture constraints; run `just check`.

Public API: additive played-audio PCM output tap on `@moq/watch` and AEC config option on `@moq/publish`. Wire: none.

## Required

- [Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring](/quest/0.23.x/browser-shared-audio-mixer.md) - provides the shared playback mixer worklet and its post-limiter reference-tap hook (SAB ring / `MessageChannel` fallback)

## Closes

- [#13805](https://github.com/moq-dev/moq/issues/13805)

## Related

- [#14139](https://github.com/moq-dev/moq/issues/14139) - independent-context reference bridge and separable unblocked tap/system-AEC scope
- [Browser Acoustic Echo Cancellation via wasm32 kodecs-aec AudioWorklet](/quest/0.23.x/browser-wasm-aec.md) - builds `"builtin"` `kodecs-aec` WASM worklet integration on top of this tap and config surface
- [Implement the @moq/agent TypeScript package](/quest/0.23.x/agent/js.md) - sibling split from `#13805` (Node/Bun headless audio support)
