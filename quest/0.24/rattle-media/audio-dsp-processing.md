# [M] Rewrite moq-audio DSP kernels (resampler, VAD, loudness, limiter, comfort noise) in native Rattle

## Goal

Move `rs/moq-audio`'s pure DSP kernels (FIR resampler, VAD/`Activity`, loudness metering, limiter, comfort-noise synthesis, PCM splice/stretch DSP, and RNNoise-class noise suppression from `src/filter/suppress.rs`) into a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_audio_dsp`), graduating/reusing `kixel-ai/snek`'s `rattle/{fir,loudness}` where helpful, emitting via `rs/moq-audio/build.rs` (`snek`/`mir2rs` + `snek rs materialize` / `snek rs verify-package`), and deleting `nnnoiseless` and the superseded hand-written Rust DSP modules only once the native Rattle noise suppressor replaces `src/filter/suppress.rs`.

Non-goals: bus/mixer, playout ring, and codec bridges/decoders including `oxideav-*` (split into parallel [audio-bus-and-playout.md](/quest/0.24/rattle-media/audio-bus-and-playout.md)); removing OS audio device FFI here; breaking `rs/moq-audio` public APIs.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former single 52k-LOC `audio-dsp-and-bus.md` so DSP kernels land independently with dedicated audio-corpus verification.

### Steps

1. **Build and prove `rattle/moq_audio_dsp`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for FIR resampling, loudness metering (reusing `kixel-ai/snek/rattle/{fir,loudness}` patterns), peak/true-peak limiter, comfort-noise synthesis & PCM splice DSP (`doc/concept/audio-jitter/SPEC.md`), VAD/activity classification, and noise suppression replacing `rs/moq-audio/src/filter/suppress.rs` (delete `nnnoiseless` only once the native Rattle suppressor preserves the `filter` feature's noise-suppression behavior).
   - Prove bounded filter indices, zero-NaN/bounded gain/limiter math, and steady-state zero-allocation invariants in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-audio` DSP modules over:**
   - Emit via `rs/moq-audio/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), delete superseded Rust DSP code, keep `doc/concept/audio-jitter/{comfort,stretch}/corpus.json` parity green, and update `rs/moq-audio/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-audio`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle audio DSP kernels and 64-bit MIR proofs

## Related

- [Rewrite moq-audio bus/mixer, playout ring, and codec bridges in native Rattle](/quest/0.24/rattle-media/audio-bus-and-playout.md) - sibling `moq-audio` bus/playout migration
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - retires remaining Rust OS audio device shells

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
