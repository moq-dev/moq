# [M] Expose zero-copy Windows D3D11 and Linux DMA-BUF decoded surfaces in moq-ffi

## Goal

Expose zero-copy Windows D3D11 shared-texture handles (Media Foundation) and Linux DMA-BUF descriptors with format, modifier, and plane metadata (VA-API and Jetson V4L2) from `rs/moq-video` through `rs/moq-ffi` and active wrappers (`cpp/`, `py/`, `c/`) via additive `MoqVideoDecodedFrame` accessors with explicit lifetime and synchronization bounds and negative lifecycle tests, so `obs-moq` and desktop native consumers avoid CPU RGBA readback.

Non-goals: expanding `MoqVideoSurface` (which derives `Clone, Copy` and would break `sh/api-diff` and frozen `swift/`/`kt/`/`go/` wrappers); exposing Linux NVDEC `Surface::Cuda` (explicitly excluded; stays CPU fallback); generic non-Jetson V4L2 (emits CPU `Surface::I420`); updating frozen wrappers (`go/`, `swift/`, `kt/`, `rs/libmoq`); Android `AHardwareBuffer` or encode surface input (owned by [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/parked/ffi-surfaces-and-aec.md)); or `moq-video`'s internal `wgpu` D3D11 renderer import (owned by [Direct3D11 render import](/quest/0.23.x/render-d3d11.md)).

## Plan

Imported 2027-01-01 from [moq-dev/moq#15168](https://github.com/moq-dev/moq/issues/15168).

Decided 2027-01-01 (maintainer, `/quest-import` of `#15168`): ✅ plan `[M]` in `quest/0.23.x/` using additive `MoqVideoDecodedFrame` accessors (preserving `MoqVideoSurface` unchanged and `Copy`), covering Windows Media Foundation D3D11 shared-texture handles + GPU `Flush()`/fence sync and Linux VA-API/Jetson V4L2 DMA-BUF descriptors, updating active `cpp/`/`py/`/`c/` wrappers only, and explicitly excluding Linux NVDEC `Surface::Cuda` (rejected: breaking `MoqVideoSurface` enum expansion with `Vec<DmaBufPlane>`; updating frozen `swift/`/`kt/`/`go/` wrappers; exposing CUDA pointers over FFI; keeping permanent CPU readback only).

### Verified locations on `origin/main`

- `rs/moq-ffi/src/video.rs:1284-1290, 1333-1342, 1419-1429, 1585-1604`: `HAS_SURFACE` and `decoder_output()` currently hardcode macOS/iOS and `"videotoolbox"` only; `MoqVideoSurface` derives `Clone, Copy` (cannot hold `Vec<DmaBufPlane>` without breaking `Copy` and `sh/api-diff`), and `MoqVideoDecodedFrame::surface()` maps non-Apple surfaces to `MoqVideoSurface::Unknown`.
- `rs/moq-video/src/frame.rs:2324-2355, 2392-2437, 2515-2545, 2947-2968`: `d3d11::alloc` creates NV12 textures with `MiscFlags: 0` on `moq-video`'s own `ID3D11Device`, which an external `ID3D11Device` (such as OBS's graphics device) cannot open via shared-resource APIs. `d3d11::Texture::copy_from_sample` issues `CopySubresourceRegion` without calling `Flush()` or waiting for GPU completion before handoff.
- `rs/moq-video/src/render/export/dx12.rs:34-36, 179-192, 256-277`: establishes `moq-video`'s Windows cross-device idioms: NT shared handles (`CreateSharedHandle` / `OpenSharedResource1` / `CloseHandle`), packed `adapter_luid: u64`, and `D3D11_QUERY_EVENT` + `context.Flush()` GPU completion synchronization.
- `rs/moq-video/src/decode/backend/mediafoundation.rs:59, 413`: `"mediafoundation"` decoder produces `Surface::Texture` via `Texture::copy_from_sample`.
- `rs/moq-video/src/decode/backend/vaapi.rs:72, 236-267` and `rs/moq-video/src/decode/backend/v4l2/jetson.rs:7`: the only Linux decoders that emit `Surface::DmaBuf`. Generic `rs/moq-video/src/decode/backend/v4l2.rs:56, 415` emits `Surface::I420` (CPU), and Linux-only `rs/moq-video/src/decode/backend/nvdec.rs:4, 33, 131` emits `Surface::Cuda`.
- `rs/moq-video/src/decode/backend/mod.rs:285-309`: `HARDWARE` lists `nvdec` before `vaapi` and `v4l2`, so `decoder_output()` on Linux cannot forward `Backend::Auto`/`Backend::Hardware` blindly when `surface = true` or NVIDIA hosts would pick `nvdec` (`Surface::Cuda`).
- `rs/moq-video/src/frame.rs:195, 354`: `DmaBuf::export()` duplicates the fd on demand, waits on the implicit write fence via `wait_dma_buf_readable()` (500 ms `POLLIN` bound), and returns `DmaBufExport` owning `(OwnedFd, Arc<dyn DmaBufFrame>)`.
- `rs/moq-ffi/AGENTS.md:6-7`: new object methods and new UniFFI types are additive under `sh/api-diff`; active wrappers are `cpp/`, `py/`, and `c/` (`go/`, `swift/`, `kt/`, and `rs/libmoq` are frozen/compile-compat only).

### Implementation steps

1. **Windows opt-in shared D3D11 allocation and GPU sync (`rs/moq-video`)**:
   - Extend `d3d11::alloc` (`rs/moq-video/src/frame.rs:2947-2968`) and `Texture::copy_from_sample` (`frame.rs:2392-2437`) with an opt-in shared allocation mode (keeping `MiscFlags: 0` when shared export is not requested so internal CPU/same-device paths pay no overhead).
   - Use **`D3D11_RESOURCE_MISC_SHARED | D3D11_RESOURCE_MISC_SHARED_NTHANDLE`** (no keyed mutex) as the default shared mode: each `copy_from_sample` texture is an immutable per-frame NV12 copy written once and never overwritten while held, so NT handles work cleanly with both OBS (`gs_texture_open_nt_shared` / `ID3D11Device1::OpenSharedResource1`) and `wgpu` D3D12 (`ID3D12Device::OpenSharedHandle` for `/quest/0.23.x/render-d3d11.md`) without forcing keyed-mutex acquire/release protocols.
   - Synchronize cross-device handoff before exporting the shared handle: call `context.Flush()` and wait on a `D3D11_QUERY_EVENT` (with a bounded timeout mirroring `DMA_BUF_FENCE_TIMEOUT` so a wedged device returns an error rather than hanging) so the `CopySubresourceRegion` blit has completed before another `ID3D11Device` samples the NV12 texture.
   - Add an additive public method on `d3d11::Texture` (e.g. `export_shared(&self) -> Result<D3d11SharedExport, Error>`) that calls `IDXGIResource1::CreateSharedHandle(None, DXGI_SHARED_RESOURCE_READ, None)`, packages the owned `HANDLE` with a ref-counted `Texture` keepalive (`ID3D11Texture2D` + `ID3D11Device`), packed `adapter_luid: u64` (matching `dx12.rs:34-36` so consumers on hybrid-GPU hosts can verify adapter affinity before opening and fall back to CPU `pixels()` on mismatch), `dxgi_format: u32` (`DXGI_FORMAT_NV12`), `width`, `height`, and `color: Option<Color>` (from `Texture::color` populated by `Decoder::deliver`), and calls `CloseHandle` on drop.
   - Wire the opt-in shared-surface flag through `moq_video::decode::Config` / `Output` (additive on `#[non_exhaustive]` `decode::Config`) so `MediaFoundation::open` enables shared allocation when FFI requests `surface = true`. If a driver refuses shared NV12 creation, return an explicit error/fallback rather than handing out an unshareable handle.
2. **Additive desktop surface accessors and backend selection (`rs/moq-ffi`)**:
   - Keep `MoqVideoSurface` (`rs/moq-ffi/src/video.rs:1333-1342`) unchanged (`Clone, Copy`). On Windows MF and Linux VA-API/Jetson with `output.surface = true`, `MoqVideoDecodedFrame::surface()` continues returning `Ok(Some(MoqVideoSurface::Unknown))`.
   - Add additive UniFFI types and `MoqVideoDecodedFrame` methods:
     - `MoqVideoD3d11Surface` (`uniffi::Object`): owns `Mutex<Option<D3d11SharedExport>>`; exposes `handle(&self) -> Result<u64, MoqError>` (borrowed NT `HANDLE` valid only while open; caller must not `CloseHandle` it), `adapter_luid(&self) -> u64`, `dxgi_format(&self) -> u32`, `width(&self) -> u32`, `height(&self) -> u32`, `color(&self) -> Option<MoqVideoColor>` (populated from the texture's `color`, mirroring `MoqVideoDmaBufSurface::color()` so OBS and native consumers preserve full-range and matrix/primaries/transfer labels), and idempotent `close(&self)` that closes the NT `HANDLE` and drops the texture ref immediately (`handle()` afterward fails with `MoqError::Closed`).
     - `MoqVideoDmaBufPlane` (`uniffi::Record`: `offset: u32`, `stride: u32`) and `MoqVideoDmaBufSurface` (`uniffi::Object`): owns `Mutex<Option<DmaBufExport>>` (holding the duplicated `OwnedFd` + producer lease `Arc<dyn DmaBufFrame>` after `wait_dma_buf_readable`'s 500 ms `POLLIN` fence wait); exposes `fd(&self) -> Result<i32, MoqError>` (borrowed fd valid only while this object is open; caller must not `close(2)` it), `drm_format(&self) -> u32`, `modifier(&self) -> u64`, `width(&self) -> u32`, `height(&self) -> u32`, `planes(&self) -> Vec<MoqVideoDmaBufPlane>`, `color(&self) -> Option<MoqVideoColor>`, and idempotent `close(&self)` that closes the `OwnedFd` and releases the producer lease immediately (`fd()` afterward fails with `MoqError::Closed`).
     - `MoqVideoDecodedFrame::d3d11_surface(&self) -> Result<Option<Arc<MoqVideoD3d11Surface>>, MoqError>` and `MoqVideoDecodedFrame::dmabuf_surface(&self) -> Result<Option<Arc<MoqVideoDmaBufSurface>>, MoqError>`: return `Err(MoqError::Closed)` after `frame.close()`, `Ok(None)` when the frame is CPU I420 or a different platform surface, and a fresh release-managed export when backed by `Surface::Texture` (Windows) or `Surface::DmaBuf` (Linux). An already-exported surface keeps its own ref/lease alive until its own `close()`/`Drop` so closing the frame does not race an in-flight GPU import; closing both releases all decoder resources immediately.
   - Update `HAS_SURFACE` and `decoder_output()` (`rs/moq-ffi/src/video.rs:1585-1604`):
     - Apple: unchanged (`"videotoolbox"`).
     - Windows: `Auto | Hardware | Named("mediafoundation")` selects `"mediafoundation"` with shared D3D11 allocation enabled; software or other named backends fail with `MoqError::Unsupported`.
     - Linux: enable when `vaapi` or `v4l2` is compiled in. Explicitly reject `Backend::Named("nvdec")` with `MoqError::Unsupported` (`Surface::Cuda` stays CPU fallback). For `Auto | Hardware`, exclude `nvdec` and select DMA-BUF-capable hardware decoders (`vaapi`, and `v4l2` on Jetson NVMM) so NVIDIA desktop hosts do not silently pick `nvdec`. Allow `Named("vaapi")` and `Named("v4l2")` (noting that if VA-API degrades to `Export::Downloading` in `vaapi.rs:236-267` or generic non-Jetson V4L2 emits `Surface::I420`, `dmabuf_surface()` cleanly returns `Ok(None)` and `pixels()` still succeeds).
3. **Sync active language wrappers (`cpp/`, `py/`, `c/`)**:
   - Regenerate and expose the new `MoqVideoDecodedFrame` accessors and surface handle types in `cpp/moq`, `py/moq-rs` (`py/moq-rs/moq/video.py` + `__all__` + docstrings), and `c/moq` (per `rs/moq-ffi/AGENTS.md:7`, do NOT touch frozen `go/`, `swift/`, `kt/`, or `rs/libmoq`).
   - Add wrapper tests in `cpp/moq/test/`, `py/moq-rs/tests/`, and `c/moq/test/` exercising the new accessors, `None` return on CPU frames, and post-`close()` errors.
4. **Verification and negative lifecycle tests**:
   - Add unit and FFI lifecycle tests covering:
     - Stale-handle / post-`close()` checks on `MoqVideoDecodedFrame::d3d11_surface()`, `dmabuf_surface()`, `MoqVideoD3d11Surface::handle()`, and `MoqVideoDmaBufSurface::fd()` returning `MoqError::Closed`, plus idempotent double-`close()`.
     - Concurrent `close()` vs export/handle-read stress test confirming no panic, leaked fd/handle, or stranded lease.
     - Unsupported backend rejections (`surface = true` with `Backend::Software`, `Backend::Named("nvdec")`, or unsupported platform/feature builds returning `MoqError::Unsupported`).
     - Fallback behavior: CPU `Surface::I420` frames return `Ok(None)` from both desktop accessors while `pixels()` succeeds.
     - On Linux with VA-API / synthetic DMA-BUF (`DmaBuf::new` with a `memfd` in unit tests): verify `export()` -> `dmabuf_surface()` fd dup, `POLLIN` readiness/timeout error handling, plane/format/modifier round-trip, and producer lease release on `close()`/`Drop`.
     - On Windows with D3D11: verify opening the exported NT handle on a second `ID3D11Device` (`OpenSharedResource1`), verifying `adapter_luid` matches, reading back expected NV12 pixels after `Flush()`/query sync, and closing both handles cleanly. Record any platform not run locally as unverified in `## Validation`.
   - Run `just api-diff --deny` (confirming strictly additive ABI across Rust and wrappers), `just check`, `just test interop --changed origin/main`, and `just ci`.

Public API: additive (new `MoqVideoDecodedFrame` desktop surface accessors + `moq-video` shared D3D11 opt-in; no breaking changes). Wire: none.

## Hosts

- linux - run VA-API / DMA-BUF unit and FFI tests, `just api-diff --deny`, and `just test interop --changed origin/main`
- windows - validate cross-device D3D11 `OpenSharedResource1` import, `Flush()`/`D3D11_QUERY_EVENT` sync, and NV12 readback on real hardware

## Closes

- [#15168](https://github.com/moq-dev/moq/issues/15168)

## Related

- [Direct3D11 render import](/quest/0.23.x/render-d3d11.md) - shares Windows D3D11 NT-handle cross-device interop
- [Measure and gate native glass-to-glass latency in moq-cli and moq-watch](/quest/0.23.x/glass-to-glass-latency-native.md) - tracks native decode-to-present latency
- [Expose zero-copy GPU surfaces and moq-audio AEC/bus in moq-ffi](/quest/parked/ffi-surfaces-and-aec.md) - Apple/Android mobile surfaces and encode surface input
