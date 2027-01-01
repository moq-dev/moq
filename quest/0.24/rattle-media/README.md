# [XS] Rewrite moq-watch, moq-publish, moq-transcode, moq-audio, and moq-video cores in native Rattle

## Goal

Move every pure media orchestration, playout, ABR, simulcast, transcode-ladder, audio DSP/bus, and video pipeline state machine across `rs/moq-watch`, `rs/moq-publish`, `rs/moq-transcode`, `rs/moq-audio`, and `rs/moq-video` into proven `#![never_panics]` `#![total]` native Rattle crates (`rattle/`), published to `crates.io` via `snek`/`mir2rs` (and shared with browser JS via `snek js` where applicable), leaving only thin platform hardware/OS capture, decode, encode, and audio/video output FFI shims ahead of [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md).

Once all five child quests merge, verify combined proofs (`snek prove --check`, `snek upload --check`, `snek rs verify-package`), trust-boundary docs across all five media crates, and delete this epic `README.md`.

Non-goals: duplicating codecs or hardware encoder/decoder wrappers owned by `moq-dev/kodecs` (`kodecs-{h264,h265,opus,aac,aec,yuv,nvenc,vaapi,v4l,mediacodec,mediafoundation,videotoolbox,vkvideo,alsa,pipewire}`); replacing Rust OS/GPU/audio FFI crates (`cpal`, `ash`, `cudarc`, `objc2`, `libloading`) here (owned by [native-audio-video-foreign-shims.md](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md)); breaking published public APIs outside a breaking cycle.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ split the pure media-layer Rust migration into five parallel `[M]` quests in `0.24` so `moq-watch`, `moq-publish`, `moq-transcode`, `moq-audio`, and `moq-video` share proven native Rattle cores across Rust (`mir2rs`), JS (`snek js`), and `snek ffi` (rejected: keeping media orchestration, transcode ladders, and audio/video pipelines in Rust).

Parallel child quests:

1. [watch-and-publish-core.md](/quest/0.24/rattle-media/watch-and-publish-core.md) (`[M]`): full headless `moq-watch` and `moq-publish` state machines in native Rattle over `rattle/playout_clock`.
2. [transcode-core.md](/quest/0.24/rattle-media/transcode-core.md) (`[M]`): `rs/moq-transcode` ladder, demand/active/warm pool, and pipeline orchestration in native Rattle.
3. [audio-dsp-and-bus.md](/quest/0.24/rattle-media/audio-dsp-and-bus.md) (`[M]`): `rs/moq-audio` DSP, `Bus`/`Strip`/`Mix`/`Minus`, playout ring, resampler, VAD, loudness, and limiter in native Rattle.
4. [video-abr-and-geometry.md](/quest/0.24/rattle-media/video-abr-and-geometry.md) (`[M]`): `rs/moq-video` bitrate/resolution ABR control, rotation/crop/aspect/resize filter planning, HDR-to-SDR tone-map math, and software YUV orchestration in native Rattle.
5. [video-pipeline-lifecycle.md](/quest/0.24/rattle-media/video-pipeline-lifecycle.md) (`[M]`): `rs/moq-video` encode/decode session lifecycles, concealed picture-loss/IDR recovery, and hardware-backend capability selection in native Rattle.

Public API: none (internal engine cutovers preserving public Rust/JS APIs). Wire: none.

## Related

- [Build unified sans-IO playout, sync, and jitter core in Rattle](/quest/0.23.x/rattle-playout-spike.md) - foundational `rattle/playout_clock` core
- [Headless native player and publisher SDK](/quest/0.24/mobile-sdk/README.md) - native watch/publish SDK surface backed by these Rattle cores
- [Replace Rust OS/GPU/audio FFI shells in moq-audio and moq-video with native Rattle foreign shims](/quest/parked/rattle-native-exit/native-audio-video-foreign-shims.md) - final Rust FFI driver retirement

## Hosts

- linux - `snek prove --check`, MIR upload check, and `snek rs verify-package` run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
