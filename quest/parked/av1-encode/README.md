# [XS] AV1 hardware encoding (NVENC and VA-API) for AV1 transcode rungs

## Goal

`moq-video` encodes AV1 on NVENC (Ada+) and VA-API with sequence headers repeated on every keyframe for late joiners, `moq-ffi` and all language wrappers expose AV1 encoding, `moq-transcode` supports AV1 rungs, unsupported hardware refuses AV1 cleanly, and CLI/library docs reflect AV1 encoding across both backends.

Non-goals: software AV1 encoding (SVT-AV1/rav1e).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12147](https://github.com/moq-dev/moq/issues/12147)): ✅ plan NVENC AV1 and VA-API AV1 as separate parallel quests (VA-API gated on upstream `kodecs-vaapi`, unparking `nvenc-av1.md` and mirroring `Codec::Av1` across `moq-ffi` and its wrappers) (rejected: combining NVENC and VA-API into one blocked quest; closing).

VA-API AV1 and the shared `Codec::Av1` surface have landed. Once `nvenc.md` lands too, verify end-to-end AV1 transcode rung documentation and CLI examples across both backends (`doc/bin/cli/transcode.md`, `rs/moq-transcode/README.md`, `rs/moq-video/README.md`), confirm both backends agree on `Codec::Av1` probe/refusal and `av01` catalog metadata, and delete this epic to close [#12147](https://github.com/moq-dev/moq/issues/12147).

Public API: none (each child quest ships its own additive surface). Wire: none.

## Closes

- [#12147](https://github.com/moq-dev/moq/issues/12147)
