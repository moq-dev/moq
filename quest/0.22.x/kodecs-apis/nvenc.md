# [M] Adopt kodecs-nvenc's safe one-call encoder API

## Goal

`moq-video`'s NVENC encoder (`rs/moq-video/src/encode/backend/nvenc.rs`) uses `kodecs-nvenc`'s safe one-call `Encoder` and `cuda::Buffer` API, deleting all raw `nvEncodeAPI` driver structs, the `unsafe` CUDA/NVENC calls, and the manual `libcuda` `libloading` probe from that backend, with no change to `moq-video`'s public API.

Non-goals: migrating NVDEC (`rs/moq-video/src/decode/backend/nvdec.rs`, tracked separately by `quest/m2/kodecs-nvenc-decoder.md` upstream), new encoder features, or public API changes.

## Plan

Per [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) (`quest/m2/kodecs-nvenc-encoder.md` upstream), `kodecs-nvenc` replaces raw driver structs and split submit/finish calls with a safe `encode::Config`, one `Encoder::encode(&input, Force::Idr)` returning `{ data, keyframe }`, owned `cuda::Buffer`, and non-panicking `libcuda` loading.

- Bump `kodecs-nvenc` in `Cargo.toml`, `Cargo.lock`, and `rs/Cargo.nix`.
- Update `rs/moq-video/src/encode/backend/nvenc.rs` to:
  - Delete all `kodecs_nvenc::sys::nvEncodeAPI::*` raw struct configuration and the `unsafe` CUDA/NVENC calls (`nvenc.rs:47,161,266,313`).
  - Delete the split `EncodePictureParams` / `Submission` / `drain_output` path (`nvenc.rs:395,538`) and use the single `encode` call and returned `keyframe` flag.
  - Delete the manual `libcuda` `libloading` probe (`nvenc.rs:610-617`), relying on `kodecs-nvenc`'s fallible loader error, and check whether `libloading` can be removed from `rs/moq-video/Cargo.toml`'s `nvidia` feature if nothing else in `moq-video` uses it (keep Vulkan `ash` probing if still needed for device queries).
  - Use `cuda::Buffer` for owned NV12 input memory.
- Leave `rs/moq-video/src/decode/backend/nvdec.rs` compiling cleanly (upstream keeps `sys` public for NVDEC).
- Verify no `kodecs_nvenc` types leak into `moq-video`'s public API, verify the loader-missing test still reports a clear reason without panicking, and run NVENC encode tests on an NVIDIA Linux host (`nixos`).

Public API: none. Wire: none.

## Hosts

- linux - needs an NVIDIA GPU (such as `nixos`) to verify NVENC encoding end-to-end

## Waiting

- moq-dev/kodecs: a `kodecs-nvenc` release ships the safe one-call `Encoder` API and `cuda::Buffer`. Check: `quest/m2/kodecs-nvenc-encoder.md` is gone from `moq-dev/kodecs`'s `main`, and crates.io lists that release.

## Related

- [moq-dev/moq#13220](https://github.com/moq-dev/moq/issues/13220) - tracking issue for adopting redesigned kodecs APIs
- [moq-dev/kodecs#449](https://github.com/moq-dev/kodecs/pull/449) - upstream API redesign plan
- [Name NVENC's minimum size in Error::BelowMinimum](/quest/0.22.x/nvenc-minimum-size.md) - touches `rs/moq-video/src/encode/backend/nvenc.rs` loader checks
