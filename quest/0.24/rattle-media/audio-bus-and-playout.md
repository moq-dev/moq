# [M] Rewrite moq-audio bus/mixer, playout ring, and codec bridges in native Rattle

## Goal

Move `rs/moq-audio`'s mixer/bus, playout ring, and codec-bridge state machines (`playout.rs`, `bus.rs` `Bus`/`Strip`/`Mix`/`Minus` with retention/stats, and `decode`/`encode` track bridges over `kodecs-opus`, `kodecs-aac`, and `kodecs-aec`) into a proven `#![never_panics]` `#![total]` native Rattle crate (`rattle/moq_audio_bus`), emitting via `rs/moq-audio/build.rs` (`snek`/`mir2rs` + `snek rs materialize` / `snek rs verify-package`), and isolating platform audio device I/O (`cpal`, CoreAudio/ScreenCaptureKit, WASAPI, ALSA/PipeWire, AAudio) ahead of [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md).

Non-goals: audio DSP filters/resampler/VAD/loudness/limiter/comfort-noise (split into parallel [audio-dsp-processing.md](/quest/0.24/rattle-media/audio-dsp-processing.md)); duplicating Opus/AAC/AEC codecs owned by `moq-dev/kodecs`; removing OS audio device FFI here; breaking `rs/moq-audio` public APIs.

## Plan

Split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`) from the former single 52k-LOC `audio-dsp-and-bus.md` so the bus/playout/codec-bridge state machines and pure DSP kernels each land cleanly as focused `[M]` quests.

### Steps

1. **Build and prove `rattle/moq_audio_bus`:**
   - Implement `#![never_panics]` `#![total]` Rattle modules for the lock-free/bounded PCM playout ring, `Bus`/`Strip`/`Mix`/`Minus` multi-source mixing with retention and stats (`0.23.x/audio-bus-retention.md`, `0.23.x/audio-limiter-and-bus-stats.md`), and Opus/AAC/AEC codec-frame bridges over `kodecs-{opus,aac,aec}`. Keep `oxideav-*` decoder fallbacks (`oxideav-ac3` for Linux AC-3/E-AC-3, `oxideav-aac` for Linux HE-AAC and multichannel AAC rejected by `symphonia` per `rs/moq-audio/src/decode/backend/mod.rs:11-16`) intact until a verified native-Rattle / `kodecs-*` decoder replaces each specific codec.
   - Prove bounded ring indices and zero allocation on steady-state audio callbacks (`specs/Allows.antt` `no_more` where feasible) in 64-bit Rattle MIR; upload MIR via `snek upload`.
2. **Cut `rs/moq-audio` bus/playout/bridge modules over:**
   - Add std-only zero-`build-dep` `rs/moq-audio/build.rs` (`snek rs emit` + `rattle_packaged` / `snek rs materialize` / `snek rs verify-package`), route bus/playout/codec-bridge modules through `rattle/moq_audio_bus`, delete superseded Rust code, and keep `0.23.x/audio-quality-native-skip-budgets.md` tests green.
   - Document proven-vs-tested trust boundaries in `rs/moq-audio/README.md`.
3. **Verify:** Run `snek prove --check`, `snek upload --check`, `snek rs verify-package`, `just rs fast moq-audio`, `just api-diff --deny`, and `just ci`.

Public API: none. Wire: none.

## Role

- advice - native Rattle audio bus/playout state machines and 64-bit MIR proofs

## Related

- [Rewrite moq-audio DSP kernels (resampler, VAD, loudness, limiter, comfort noise) in native Rattle](/quest/0.24/rattle-media/audio-dsp-processing.md) - sibling `moq-audio` DSP migration
- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - playout policy core paired with `moq_audio_bus`
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - retires `cpal`/ObjC/Windows Rust device shells

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
