# [S] Lookahead limiter on native playback mixer

## Goal

Replace the hard `clamp(-1.0, 1.0)` clip on summed playback streams in `rs/moq-audio/src/playback/mixer.rs:467-470` with `moq-audio`'s existing lookahead limiter (`LimiterStage` in `rs/moq-audio/src/filter/dynamics.rs:204-290`), running it before the AEC reference tap and accounting for its 5 ms lookahead in reported output latency, without pulling `nnnoiseless` into the `playback` feature.

Non-goals: changing public `moq-audio` APIs or wire formats, or adding a new third-party DSP dependency.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14139](https://github.com/moq-dev/moq/issues/14139)): ✅ reuse the existing 5 ms lookahead limiter in `rs/moq-audio/src/filter/dynamics.rs` on the native playback mixer bus immediately instead of hard-clipping or waiting for `kodecs-aec`.

### 1. Decouple the lookahead limiter from the `filter` feature gate

- `rs/moq-audio/Cargo.toml:30` gates `filter` on `dep:nnnoiseless` and `rs/moq-audio/src/lib.rs:109` gates `pub mod filter` on `#[cfg(feature = "filter")]`.
- Extract the pure-Rust lookahead limiter (`LimiterStage` and its 5 ms `LOOKAHEAD` at `rs/moq-audio/src/filter/dynamics.rs:40, 204-290`) into an internal always-compiled module (or sub-module compiled whenever `filter` or `playback` is enabled) so `playback` reuses the exact same implementation without pulling in `nnnoiseless`.

### 2. Wire into `Mixer::fill` before the AEC reference tap

- In `rs/moq-audio/src/playback/mixer.rs:467-470`, replace the hard `sample.clamp(-1.0, 1.0)` loop on `bus[..samples]` with the lookahead limiter stage (zero per-callback heap allocations; pre-allocated buffers sized to the mixer's channel count and sample rate).
- Keep the limiter strictly **before** the AEC reference tap (`rs/moq-audio/src/playback/mixer.rs:479-485`) so the far-end reference pushed to the echo canceller matches the peak-limited audio sent to the speaker, avoiding nonlinear mismatch between speaker output and reference.

### 3. Account for the 5 ms lookahead in reported output latency

- Add the limiter's `window - 1` (5 ms) lookahead delay to the playback latency reported through `Mixer::latency` (`rs/moq-audio/src/playback/mixer.rs:273-275`) and `Observer` (`rs/moq-audio/src/playback/observe.rs:363-370`) so A/V sync, playout delay telemetry, and AEC delay estimation remain accurate.

### 4. Verification

- Add unit tests in `rs/moq-audio/src/playback/mixer.rs` verifying that:
  - Summed multi-sink overdrive stays within full scale without hard-clipping discontinuities.
  - The AEC reference tap receives the post-limiter signal.
  - Reported output latency includes the 5 ms lookahead.
- Verify `cargo check -p moq-audio --no-default-features --features playback` builds without `filter`/`nnnoiseless`, and run `just check`.

Public API: none (internal playback quality fix, no breaking API change). Wire: none.

## Related

- [#14139](https://github.com/moq-dev/moq/issues/14139) - split out native playback mixer limiter item
- [Share one playback AudioContext, mixer AudioWorklet, and lock-free audio ring](/quest/0.24/browser-shared-audio-mixer.md) - browser shared mixer master soft-knee limiter counterpart
