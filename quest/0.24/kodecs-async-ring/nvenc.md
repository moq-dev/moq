# [M] Adopt kodecs-nvenc async submit/receive rings in moq-video

## Goal

`moq-video` migrates NVENC encode and NVDEC decode to the breaking `kodecs-nvenc` async submit/receive ring API at queue depth 1, keeping today's zero-frame-buffered encode latency (each frame's output ready within its `encode` call) and reusing caller-provided bitstream/staging buffers where the settled API exposes them.

Non-goals: adding a public queue-depth configuration API (deferred by maintainer decision); holding an encoded frame in flight across `encode` calls (which would add a frame of latency and break `Backend::rehearsal`); exposing `kodecs-nvenc` types publicly; blocking on or modifying the VA-API backend.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13809](https://github.com/moq-dev/moq/issues/13809)): ✅ split into two `[M]` quests (one per backend, each waiting on its own `kodecs` release), keeping queue depth at 1 and deferring any public queue-depth configuration API (rejected: adding public queue-depth configuration now; closing until `kodecs` ships).

Baseline: `Nvenc.target` (`rs/moq-video/src/encode/backend/nvenc.rs:135, 254-268`) already creates and registers its CUDA input target once per session and reuses it across frames (`Surface::Vulkan` and `Surface::Cuda` stay GPU-resident without CPU download via `target.fill(gpu)`), and NVDEC (`rs/moq-video/src/frame/cuda.rs:231, 249`) already recycles its CUDA output buffers. At queue depth 1 with same-call completion, this quest is the required breaking `kodecs-nvenc` API migration plus reusing caller-owned bitstream buffers (and avoiding `target.fill` for matching-size `Surface::Cuda` inputs only if upstream's settled `submit` API takes shared `Arc<cuda::Buffer>` directly).

Guidance:

1. **Dependency bump**: bump `kodecs-nvenc` from `0.6.0` (`Cargo.toml:127`) to the published release carrying the settled async submit/receive ring API, regenerating `Cargo.lock` and `rs/Cargo.nix`. Upstream `moq-dev/kodecs` (`quest/m2/hw-async-pipeline/nvenc.md`) currently conflicts with `kodecs-nvenc-api-spike` (`Arc` vs by-value buffers); wait for the reconciled, published release rather than targeting an unpublished branch.
2. **Encode backend (`rs/moq-video/src/encode/backend/nvenc.rs`)**:
   - Replace `self.encoder.encode(target.buffer(), force)` (`nvenc.rs:265`) with the async submit/receive ring API at queue depth 1, submitting and receiving each frame's packet **within the same `encode()` call** so nothing is buffered across calls (`flush()` stays a no-op, matching `nvenc.rs:285` and `Backend::rehearsal` at `rs/moq-video/src/encode/backend/mod.rs:149`).
   - Preserve single-session `self.target` (`cuda::Target`) reuse, GPU-resident `Surface::Vulkan` / `Surface::Cuda` input handling, and the safety invariant that a target whose encode fails is dropped rather than reused while NVENC may still read it; reuse a caller-provided output bitstream buffer if the settled `receive` API accepts `&mut Vec<u8>` without an extra copy into `Bytes`.
   - Preserve `set_bitrate`, forced IDR cuts (`Force::Idr`), and error mapping.
   - Note: open PR [moq-dev/moq#12900](https://github.com/moq-dev/moq/pull/12900) touches shared `moq-video` backend/encoder files; reconcile against its landed changes.
3. **Decode backend (`rs/moq-video/src/decode/backend/nvdec.rs`)**:
   - Migrate `kodecs_nvenc::decode::Decoder` (in `nvdec.rs`, not `nvenc.rs`) to the breaking `submit`/`receive`/`flush` API at queue depth 1, preserving `Submitted` timestamp restoration, `undecoded()` accounting, recycled `Surface::Cuda` wrapping via `cuda::Frames`, and `flush()` drain ordering.
4. **Hardware validation**:
   - Verify on Linux with an NVIDIA GPU (such as `nixos`'s RTX 3070 Ti): encode and decode pixel parity, NVDEC -> NVENC `Surface::Cuda` transcode, `Surface::Vulkan` conversion path, forced IDR cuts, `Backend::rehearsal` behavior, and safe target drop on encode failure.

Public API: none (`kodecs-nvenc` stays internal to `moq-video`; queue depth stays fixed at 1). Wire: none.

## Hosts

- linux - NVENC and NVDEC backends are Linux-only (`#[cfg(all(target_os = "linux", feature = "nvidia"))]`) and hardware verification needs an NVIDIA GPU (such as `nixos`'s RTX 3070 Ti)

## Waiting

- moq-dev/kodecs: a published `kodecs-nvenc` release after `0.6.0` ships the settled async submit/receive ring API (upstream `quest/m2/hw-async-pipeline/nvenc.md`, reconciled with `kodecs-nvenc-api-spike`). Check: `quest/m2/hw-async-pipeline/nvenc.md` is gone from `moq-dev/kodecs`'s `main` and crates.io lists the release.

## Closes

- [#13809](https://github.com/moq-dev/moq/issues/13809)

## Related

- [Adopt kodecs-vaapi async submit/receive rings in moq-video](/quest/0.24/kodecs-async-ring/vaapi.md) - parallel VA-API backend quest from [#13809](https://github.com/moq-dev/moq/issues/13809); if this quest lands first, move `## Closes` there instead of closing the issue; whichever lands second closes it and deletes the empty group `README.md`
