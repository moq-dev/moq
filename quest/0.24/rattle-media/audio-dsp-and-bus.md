# [M] Rewrite moq-audio DSP, bus/mixer, playout ring, and codec bridge cores in native Rattle

## Goal

Move all pure audio processing and state-machine code in `rs/moq-audio` (~53.3k LOC - `playout.rs`, `bus.rs` `Bus`/`Strip`/`Mix`/`Minus`, resampler, VAD/`Activity`, loudness/limiter, comfort-noise/PCM splice DSP, and `decode`/`encode` track bridges over `kodecs-opus`, `kodecs-aac`, and `kodecs-aec`) into proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/moq_audio_core`), graduating/reusing `kixel-ai/snek`'s `rattle/{fir,loudness}` where helpful, emitting `rs/moq-audio` via `snek`/`mir2rs` (`snek rs materialize` / `snek rs verify-package`), and isolating platform audio device I/O (`cpal`, CoreAudio/ScreenCaptureKit, WASAPI, ALSA/PipeWire, AAudio) to thin edge adapters ahead of [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md).

Non-goals: duplicating Opus/AAC/AEC codecs owned by `moq-dev/kodecs`; removing platform OS audio device FFI here (handled in [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md)); breaking `rs/moq-audio` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ move `rs/moq-audio`'s pure DSP, mixer bus, playout ring, limiter, and codec-bridge logic into native Rattle (deleting Rust `nnnoiseless`/`oxideav-*` fallbacks as `kodecs-{opus,aac,aec}` graduate) so only thin OS audio-device FFI remains outside Rattle (rejected: keeping audio DSP/mixing/playout in hand-written Rust).

### Steps

1. **Build and prove `rattle/moq_audio_core`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for lock-free/bounded PCM playout ring, `Bus`/`Strip`/`Mix`/`Minus` multi-source audio mixing with retention/limiter/stats (`0.23.x/audio-bus-retention.md`, `0.23.x/audio-limiter-and-bus-stats.md`), FIR resampling and loudness metering (reusing `kixel-ai/snek/rattle/{fir,loudness}` patterns), comfort-noise & PCM splice DSP (`doc/concept/audio-jitter/SPEC.md`), VAD/activity classification, and Opus/AAC/AEC codec-frame bridges over `kodecs-{opus,aac,aec}`.
   - Prove bounded ring indices, zero-NaN/bounded gain/limiter math, and zero allocation on steady-state audio callbacks (`specs/Allows.antt` `no_more` where feasible) in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-audio` over and shrink Rust to OS device I/O only:**
   - Add std-only zero-`build-dep` `rs/moq-audio/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route pure DSP/bus/playout/codec-bridge modules through `rattle/moq_audio_core`, and delete the superseded hand-written Rust code.
   - Keep `doc/concept/audio-jitter/{comfort,stretch}/corpus.json` and `0.23.x/audio-quality-native-skip-budgets.md` parity/quality tests green.
   - Document proven-vs-tested trust boundaries in `rs/moq-audio/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-audio`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle audio DSP, mixer/bus state machines, and 64-bit MIR proofs

## Related

- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - playout policy core paired with `moq_audio_core`'s PCM splice/comfort-noise DSP
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - retires `cpal`/ObjC/Windows Rust device shells

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
