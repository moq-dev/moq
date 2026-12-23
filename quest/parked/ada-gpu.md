# [XS] An Ada NVIDIA GPU is available

## Goal

An Ada-generation or newer NVIDIA GPU is available to verify AV1 NVENC encoding, on a CI host, a maintainer's machine, or a contributor's verified Ada hardware. The current GPU host (`nixos`) is an RTX 3070 Ti (Ampere), which has no AV1 NVENC.

This quest tracks a condition outside the repository. When it holds, delete this quest and every `Required` entry that links it.

## Plan

Unparked 2026-12-17 following consumer demand in [moq-dev/moq#12147](https://github.com/moq-dev/moq/issues/12147), where the reporter (`bgreenway`) also offered to contribute and verify on Ada hardware. An external PR verified on Ada hardware satisfies this gate alongside host availability.

## Waiting

- Maintainer (PC): an Ada-generation or newer NVIDIA GPU is reachable to verify AV1 NVENC encoding (an external contributor PR from [moq-dev/moq#12147](https://github.com/moq-dev/moq/issues/12147) verified on Ada hardware deletes this quest together with `nvenc.md`); verify with `nvidia-smi` showing an Ada+ GPU and `NV_ENC_CODEC_AV1_GUID` support.

## Related

- [NVENC AV1 encoding](/quest/parked/av1-encode/nvenc.md) - blocked on Ada hardware verification
