# [S] Pool CPU video frame buffers and vectorize UV pack/unpack in moq-video

## Goal

Eliminate per-frame multi-MB `vec![0u8; ...]` zero-fill heap allocations across `rs/moq-video`'s CPU frame conversion, download, and resize paths (`convert.rs`, `frame.rs`) via a bounded reusable CPU frame pool, and replace scalar 2-byte `interleave_uv` / `deinterleave_uv` loops with SIMD (`yuv` crate), pushing CPU frame handling toward memory-bandwidth physics limits (0 steady-state heap allocations/frame, ~15–40 GB/s/core, <0.5 ms per 1080p frame).

Non-goals: CUDA GPU pool sizing (`rs/moq-video/src/frame/pool.rs` already pools CUDA buffers; cold-start backlog is owned by [transcode-compressed-cold-backlog.md](/quest/0.24/transcode-compressed-cold-backlog.md)); Metal/DX12 render export parity (split into parallel [render-export-metal-dx12-parity.md](/quest/0.24/render-export-metal-dx12-parity.md)); breaking `moq-video` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ split CPU frame pooling + SIMD UV (`0.23.x`, platform-independent) from Metal/DX12 render export (`0.24`, platform-specific GPU work) so both land in parallel.

### Verified baseline

- `rs/moq-video/src/convert.rs:142`: allocates `let mut data = vec![0; len];` (8.3 MB at 1080p RGBA, 33 MB at 4K RGBA per frame = 0.5–2.0 GB/s of fresh zero-filled page faults at 60 fps, immediately overwritten by `yuv420_to_rgba`), plus `surface.to_i420()` allocating another 3.1–12.4 MB `Vec<u8>`.
- `rs/moq-video/src/frame.rs:1055, 1117, 1177, 1213, 1264, 1653, 1944, 2600, 2979`: 9 separate per-frame `vec![0u8; ...]` allocations across `from_rgba`, `from_bgra`, `from_nv12`, `I420::resize`, DMA-BUF/VideoToolbox/D3D11 downloads, and NV12 staging.
- `rs/moq-video/src/frame.rs:1318-1339`: `interleave_uv` and `deinterleave_uv` run scalar 2-byte loops instead of SIMD routines already available in the `yuv` dependency.

### Physics floor & approach

- **Hardware floor**: At 1080p60 RGBA (8.3 MB) / NV12 (3.1 MB), a single pass over memory at 20 GB/s takes ~0.15–0.4 ms with 0 page faults and 0 heap allocations in steady state; SIMD UV interleave/deinterleave runs at memory bandwidth (~20–40 GB/s) instead of scalar loop speed.
- **Implementation**:
  1. Introduce a bounded reusable CPU frame buffer pool (keyed by byte capacity/bucket, returning buffers on drop with a documented cap and reclamation on resolution change or pool drop so memory stays strictly bounded and never leaks like an unbounded free-list).
  2. Wire `convert.rs` and the 9 `frame.rs` conversion/resize/download sites onto pooled uninitialized/reused buffers (preserving full memory safety: zero-initializing only where a downstream writer does not overwrite every byte, or writing into valid initialized pooled slices reused across frames).
  3. Replace scalar `interleave_uv` and `deinterleave_uv` (`frame.rs:1318-1339`) with SIMD paths via the existing `yuv` crate (keeping exact edge-width/odd-stride correctness).
  4. Add a `swole` benchmark in `rs/moq-video/benches/` measuring 1080p and 4K RGBA/I420/NV12 conversion + UV pack/unpack allocations, ns/frame, and effective GB/s before and after; run `just rs fast moq-video` and `just ci`.

Public API: none (internal buffer backing; preserves existing frame types). Wire: none.

## Related

- [Eliminate Metal and DX12 per-frame export allocations and host GPU waits](/quest/0.24/render-export-metal-dx12-parity.md) - parallel non-Vulkan GPU render export quest
- [Pace moq-transcode cold-start decode from compressed source groups](/quest/0.24/transcode-compressed-cold-backlog.md) - removes 128-frame decoded CUDA backlog
