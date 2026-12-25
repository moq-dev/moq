# [M] Adopt kodecs-vaapi async submit/receive rings in moq-video

## Goal

`moq-video` migrates VA-API encode and decode to the breaking `kodecs-vaapi` async submit/receive ring API at queue depth 1, keeping today's zero-frame-buffered encode latency (each frame's output ready within its `encode` call) and eliminating per-frame NV12 CPU readback allocations on the `Export::Downloading` decode path.

Non-goals: adding a public queue-depth configuration API (deferred by maintainer decision); holding an encoded frame in flight across `encode` calls (which would add a frame of latency and break `Backend::rehearsal`); exposing `kodecs-vaapi` types publicly; blocking on or modifying the NVENC/NVDEC backend.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13809](https://github.com/moq-dev/moq/issues/13809)): ✅ split into two `[M]` quests (one per backend, each waiting on its own `kodecs` release), keeping queue depth at 1 and deferring any public queue-depth configuration API (rejected: adding public queue-depth configuration now; closing until `kodecs` ships).

Baseline: VA-API decode already recycles GPU surfaces once a dropped `ExportedFrame` returns its surface to the pool (`rs/moq-video/src/decode/backend/vaapi.rs:45-52`), and VA-API encode already submits and reads back synchronously within `encode()` (`vaapi.rs:208, 222`). On the `Export::Downloading` (`Output::Cpu`) decode path, however, `kodecs-vaapi` allocates a fresh 3–12 MB NV12 `Vec<u8>` per frame that `Vaapi::convert` (`rs/moq-video/src/decode/backend/vaapi.rs:297-302`) only borrows for `I420::from_nv12` and immediately drops. At queue depth 1 with same-call encode completion, this quest is the required breaking `kodecs-vaapi` API migration plus reusing a caller-owned NV12 readback `Vec<u8>` (and output bitstream staging where the settled API avoids an extra copy).

Guidance:

1. **Dependency bump**: bump `kodecs-vaapi` from `0.7.1` (`Cargo.toml:141`) to the published release carrying the settled async submit/receive ring API, regenerating `Cargo.lock` and `rs/Cargo.nix`. Upstream `moq-dev/kodecs` (`quest/m2/hw-async-pipeline/vaapi.md`) currently overlaps with `kodecs-vaapi-picture-spike` reshaping VA-API decode; wait for the reconciled, published release rather than targeting an unpublished branch.
2. **Encode backend (`rs/moq-video/src/encode/backend/vaapi.rs`)**:
   - Replace `encode_dmabuf` / `encode_nv12` with the async submit/receive ring API at queue depth 1, submitting and receiving each frame's packet **within the same `encode()` call** so nothing is buffered across calls (`flush()` stays a no-op, matching `vaapi.rs:208, 222`, `Applied` reporting, and `Backend::rehearsal` at `rs/moq-video/src/encode/backend/mod.rs:149`).
   - Keep DMA-BUF producer leases alive until the frame's output is received (never dropping a lease before the GPU finishes reading the imported surface), preserve `self.refused` CPU fallback, dynamic `set_bitrate`, and forced IDR cuts.
   - Note: open PR [moq-dev/moq#12900](https://github.com/moq-dev/moq/pull/12900) touches shared `moq-video` backend/encoder files; reconcile against its landed changes.
3. **Decode backend (`rs/moq-video/src/decode/backend/vaapi.rs`)**:
   - Migrate `kodecs_vaapi::decode::Decoder` to the breaking `submit`/`receive`/`flush` API at queue depth 1, reusing a persistent `&mut Vec<u8>` NV12 readback buffer on the `Export::Downloading` (`Output::Cpu`) path instead of allocating per frame.
   - Preserve `Submitted` timestamp restoration, GPU surface recycling on `Export::Exporting`, `Export::Trying` / `Export::Exporting` / `Export::Downloading` fallback semantics, `VA_STATUS_ERROR_DECODING_ERROR` handling, and `flush()` draining both exported and downloaded tails.
4. **Hardware validation**:
   - Verify on Linux VA-API hardware (such as AMD Radeon VA-API or Intel iHD on `desktop`): encode and decode pixel parity, DMA-BUF zero-copy and CPU fallback, forced IDR cuts, `Backend::rehearsal` behavior, `Export::Downloading` readback buffer reuse, and decode `flush()` completeness.

Public API: none (`kodecs-vaapi` stays internal to `moq-video`; queue depth stays fixed at 1). Wire: none.

## Hosts

- linux - VA-API backend is Linux-only (`#[cfg(all(target_os = "linux", feature = "vaapi"))]`) and hardware verification needs a VA-API GPU (such as AMD Radeon or Intel iHD on `desktop`)

## Waiting

- moq-dev/kodecs: a published `kodecs-vaapi` release after `0.7.1` ships the settled async submit/receive ring API (upstream `quest/m2/hw-async-pipeline/vaapi.md`, reconciled with `kodecs-vaapi-picture-spike`). Check: `quest/m2/hw-async-pipeline/vaapi.md` is gone from `moq-dev/kodecs`'s `main` and crates.io lists the release.

## Related

- [Adopt kodecs-nvenc async submit/receive rings in moq-video](/quest/0.24/kodecs-async-ring/nvenc.md) - parallel NVIDIA backend quest from [#13809](https://github.com/moq-dev/moq/issues/13809); it owns `## Closes` and moves it here if it lands first; whichever lands second closes the issue and deletes the empty group `README.md`
