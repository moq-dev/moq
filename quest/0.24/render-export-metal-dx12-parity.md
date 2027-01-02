# [M] Eliminate Metal and DX12 per-frame export allocations and host GPU waits

## Goal

Bring `rs/moq-video/src/render/export/{metal,dx12}.rs` closer to Vulkan's non-blocking GPU export ([render-batched-export.md](/quest/0.24/render-batched-export.md)): cache `CVMetalTexture`/HAL wrappers per pooled `IOSurface` export slot and replace host `device.poll(Wait)` with GPU-side sync on Metal, reuse pooled `ID3D11Query`/shared fences and replace host `device.poll(Wait)` with GPU-side sync on DX12, and measure Metal/DX12 export cost before evaluating any single-pass NV12 shader (explicitly gated on verifying `wgpu`'s recorded `R8Unorm`/`Rg8Unorm` `STORAGE_BINDING` limitation).

Non-goals: Vulkan export batching and timeline semaphore signaling (owned by [render-batched-export.md](/quest/0.24/render-batched-export.md)); Direct3D11 render import (owned by [render-d3d11.md](/quest/0.23.x/render-d3d11.md)); CPU frame buffer pooling (split into parallel [video-cpu-frame-pool-and-simd-uv.md](/quest/0.23.x/video-cpu-frame-pool-and-simd-uv.md)); assuming single-pass Metal NV12 compute works without first clearing `render-batched-export.md`'s recorded storage-format blocker; breaking `moq-video` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ plan a dedicated `[M]` quest in `0.24` attacking verified Metal/DX12 per-frame object churn and host `device.poll(Wait)` stalls (originally deferred as unmeasured scope in [render-batched-export.md](/quest/0.24/render-batched-export.md)), while explicitly respecting `render-batched-export.md:7,14`'s recorded `R8`/`RG8` storage-flag blocker on single-pass Metal NV12.

### Verified baseline

- **Metal (`rs/moq-video/src/render/export/metal.rs:61, 83, 95-134, 202, 235-239`, `nv12.rs:34-46`)**: recreates 2 `CVMetalTexture` aliases + 2 HAL texture wrappers every frame, stalls the host CPU in `finish(device, submission)` (`device.poll(Wait)`), and runs two separate render passes per frame (reading the RGBA source texture twice). Note the recorded blocker in `render-batched-export.md:7,14`: single-pass Metal NV12 was previously rejected because `wgpu` render passes require matching attachment sizes (Y is full-res, UV is half-res), `wgpu::TextureFormat::R8Unorm`/`Rg8Unorm` lack standard `STORAGE_BINDING` support without adapter-specific format features, and `CVMetalTextureCache` currently requests `MTLTextureUsage::ShaderRead | MTLTextureUsage::RenderTarget` (not `ShaderWrite`).
- **DX12 (`rs/moq-video/src/render/export/dx12.rs:254-279`)**: creates a fresh `ID3D11Query` every frame, stalls the host CPU in `finish(device, submission)`, and executes a second BGRA->NV12 D3D11 video-processor pass.

### Physics floor & approach

- **Hardware floor**: 0 per-frame `CVMetalTexture`/HAL/`ID3D11Query` object allocations in steady state, and 0 host CPU `device.poll(Wait)` stalls per frame (GPU-side fence/event/shared-sync handoff to VideoToolbox/NVENC/MediaFoundation).
- **Implementation**:
  1. **Measure baseline first on macOS and Windows**: profile 1080p60 and 4K60 multi-rendition export on real Metal (Apple Silicon) and DX12/D3D11 hardware to attribute host wait time, object creation cost, and GPU pass time.
  2. **Metal (`metal.rs`)**:
     - Cache `CVMetalTexture` and HAL plane wrappers per pooled `IOSurface` export slot instead of recreating them every frame, releasing cleanly on slot drop/resize.
     - Replace host `device.poll(Wait)` with GPU-side Metal command-buffer/shared-event synchronization matching VideoToolbox/`IOSurface` requirements, with cancel-safe teardown.
     - **Single-pass NV12 gate (only if measurements justify it)**: only if the 2-pass RGBA->Y + RGBA->UV bandwidth dominates the Metal profile, test whether `wgpu::Features::TEXTURE_ADAPTER_SPECIFIC_FORMAT_FEATURES` + `MTLTextureUsage::ShaderWrite` on `CVMetalTextureCache` succeeds on both Apple Silicon and the paravirtual macOS CI Metal runner; if unsupported or unmeasured gain, keep the 2-pass path and record the result without breaking the recorded blocker.
  3. **DX12 (`dx12.rs`)**:
     - Reuse pooled D3D11/DX12 shared fences or query objects per export slot instead of allocating an `ID3D11Query` every frame.
     - Replace host `device.poll(Wait)` with GPU-side `ID3D12Fence` / `ID3D11Fence` shared-handle wait before D3D11/encoder consumption, and measure whether a single compute RGBA->NV12 pass beats the separate D3D11 video-processor pass on Windows GPUs (keeping only measured gains).
  4. **Verification**: Report paired before/after GPU frame time, host CPU wait time, and per-frame object allocations on macOS and Windows; run `just rs macos-test`, `just rs windows-test`, and `just ci`.

Public API: none. Wire: none.

## Related

- [Batched GPU export and Vulkan GPU timeline signaling](/quest/0.24/render-batched-export.md) - Vulkan GPU-sync and batched `queue.submit()` counterpart (records the `R8`/`RG8` storage-flag constraint)
- [Direct3D11 render import](/quest/0.23.x/render-d3d11.md) - Windows D3D11 render import counterpart
- [Pool CPU video frame buffers and vectorize UV pack/unpack in moq-video](/quest/0.23.x/video-cpu-frame-pool-and-simd-uv.md) - parallel CPU video frame pool quest

## Hosts

- macos - Metal `IOSurface` / `CVMetalTexture` export measurements and tests
- windows - DX12/D3D11 shared fence and NV12 export measurements and tests
