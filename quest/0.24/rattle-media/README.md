# [XS] Rewrite moq-watch, moq-publish, moq-transcode, moq-audio, and moq-video cores in native Rattle

## Goal

Move every pure media orchestration, playout, ABR, simulcast, transcode-ladder, audio DSP/bus, and video pipeline state machine across `rs/moq-watch`, `rs/moq-publish`, `rs/moq-transcode`, `rs/moq-audio`, and `rs/moq-video` into proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/`), published to `crates.io` via `snek`/`mir2rs` (and shared with browser JS via `snek js` where applicable), leaving only thin platform hardware/OS capture, decode, encode, and audio/video output FFI shims ahead of [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md).

Once all seven child quests merge, verify combined proofs (`snek prove --check`, `snek upload --check`, `snek rs verify-package`), trust-boundary docs across all five media crates, and delete this epic `README.md`.

Non-goals: duplicating codecs or hardware encoder/decoder wrappers owned by `moq-dev/kodecs` (`kodecs-{h264,h265,opus,aac,aec,yuv,nvenc,vaapi,v4l,mediacodec,mediafoundation,videotoolbox,vkvideo,alsa,pipewire}`); replacing Rust OS/GPU/audio FFI crates (`cpal`, `ash`, `cudarc`, `objc2`, `libloading`) here (owned by [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md)); breaking published public APIs outside a breaking cycle.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap) and re-split 2027-01-02 (maintainer, 24h PR audit `/quest-plan`): ✅ split the pure media-layer Rust migration (`rs/moq-audio` 52k LOC, `rs/moq-video` 86k LOC) into seven honest parallel `[M]` quests in `0.24` so each lands cleanly in one reviewable PR.

Parallel child quests:

1. [watch-and-publish-core.md](/quest/0.24/rattle-media/watch-and-publish-core.md) (`[M]`): full headless `moq-watch` and `moq-publish` state machines in native Rattle over `rattle/playout_clock`.
2. [transcode-core.md](/quest/0.24/rattle-media/transcode-core.md) (`[M]`): `rs/moq-transcode` ladder, demand/active/warm pool, and pipeline orchestration in native Rattle.
3. [audio-bus-and-playout.md](/quest/0.24/rattle-media/audio-bus-and-playout.md) (`[M]`): `rs/moq-audio` `Bus`/`Strip`/`Mix`/`Minus`, playout ring, and codec bridges in native Rattle.
4. [audio-dsp-processing.md](/quest/0.24/rattle-media/audio-dsp-processing.md) (`[M]`): `rs/moq-audio` FIR resampler, VAD, loudness, limiter, and comfort-noise/PCM splice DSP in native Rattle.
5. [video-abr-and-geometry.md](/quest/0.24/rattle-media/video-abr-and-geometry.md) (`[M]`): `rs/moq-video` bitrate/resolution ABR control, rotation/crop/aspect/resize filter planning, HDR-to-SDR tone-map math, and software YUV orchestration in native Rattle.
6. [video-encode-pipeline.md](/quest/0.24/rattle-media/video-encode-pipeline.md) (`[M]`): `rs/moq-video` encode session lifecycles, bounded queue scheduling, and hardware/software encoder selection in native Rattle.
7. [video-decode-pipeline.md](/quest/0.24/rattle-media/video-decode-pipeline.md) (`[M]`): `rs/moq-video` decode session lifecycles, concealed picture-loss/IDR recovery, and hardware/software decoder selection in native Rattle.

Public API: none (internal engine cutovers preserving public Rust/JS APIs). Wire: none.

## Related

- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - foundational `rattle/playout_clock` core
- [Headless native player and publisher SDK](/quest/0.24/mobile-sdk/README.md) - native watch/publish SDK surface backed by these Rattle cores
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - final Rust FFI driver retirement

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
