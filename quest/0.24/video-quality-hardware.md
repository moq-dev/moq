# [M] Hardware encoder rows gate the nightly

## Goal

The nightly scores NVENC (Ampere on `nixos`, Turing on `nixos2`) and VA-API
(Coffee Lake on `nixos2`, Arrow Lake and RADV on the desktop) on the same
clips and rungs as OpenH264. Every row has its own floor and pop ceiling, so
a driver or backend regression on any card goes red. The report puts the
backends side by side for each clip and rung, and `just test video-quality`
prints the same table locally on any GPU host.

## Plan

Decided 2026-10-28 (maintainer): every row gets floors, and an offline host
fails its job (rejected: report only; tolerating an offline host). Local runs
write their table to `.tmp/` and upload nothing. The
[harness](/test/video-quality/README.md) defines the scores and the pop metric.

| Host | GPUs | Backends |
| --- | --- | --- |
| `nixos` | RTX 3070 Ti | NVENC (Ampere) |
| `nixos2` | RTX 2070, Intel UHD 630 | NVENC (Turing), VA-API (Coffee Lake) |
| maintainer desktop | Intel Arrow Lake iGPU, AMD RX 9070 | VA-API (Arrow Lake, RADV) |

- Key a row by host, GPU lane, backend, clip, and rung, and record the device
  and driver version in the report rather than in the key. The GPU lane is a
  stable name for the card (vendor and model), since the desktop's Intel and
  AMD rows share the `vaapi` backend name. A driver update that moves a score
  then fails loudly and gets re-measured on purpose, instead of starting a
  new row that has no floor.
- Hardware output is not bit-exact across runs. Measure each row's spread
  over several nightlies before setting its floor.
- Select the backend explicitly per row, and pin each VA-API row's render
  node through `Config::device`: VA-API otherwise opens the first node, so
  both desktop rows could run on one GPU (found re-reviewing
  [moq-dev/moq#9643](https://github.com/moq-dev/moq/pull/9643)).
  moq-transcode's default prefers hardware, so a missing driver must fail
  the row, not fall back to OpenH264.
- The Vulkan Video backend (`vulkan`) joins the desktop's rows. It encodes only an external
  `Surface::Vulkan` given through `encode::Config::input`, not the harness's
  Y4M CPU frames, so its rows create a Vulkan device, upload each frame to an
  exported `OPAQUE_FD` BGRA image with a timeline, set `Config::input`, and
  check the row actually ran on the Vulkan backend.

Public API: none. Wire: none.

## Required

- [GPU CI](/quest/0.24/gpu-ci.md) - the NVIDIA driver setup on `nixos`; its `public-nvidia` runner runs this nightly's `nixos` row once GPU runners (below) allowlists the video-quality workflow
- [GPU runners](/quest/0.24/video-quality-gpu-runners.md) - `nixos2` and the desktop host runners, and the `public-nvidia` allowlist for `nixos`; this quest verifies the first hardware nightly on all three
