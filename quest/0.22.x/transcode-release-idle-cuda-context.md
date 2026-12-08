# [S] Release NVIDIA CUDA kernel context when transcoders are idle

## Goal

Replace the strong process-global `static KERNELS` cache in `rs/moq-video/src/frame/cuda.rs` with weak or active-user-scoped retention (and avoid loading CUDA resize kernels during exact-size `probe()`) so idle `moq-transcode` processes release their `Arc<CudaContext>` and hold 0 MiB of NVIDIA GPU memory both before the first subscriber arrives and after the last subscriber leaves.

## Plan

Imported 2026-12-08 from [moq-dev/moq#11161](https://github.com/moq-dev/moq/issues/11161). Placed in `0.22.x` as a Wave 1 patch-safe bug fix in shipped code (~556 MiB leaked VRAM per idle NVENC transcoder process).

Verified state on `main`:
- `rs/moq-transcode/src/config.rs:93-102` sets `encoder.resize = Some(resize)`.
- Startup ladder resolution (`rs/moq-transcode/src/catalog.rs:357`) calls `config.probe().await`, opening a throwaway encoder (`rs/moq-video/src/encode/encoder.rs:498-509`).
- `Nvenc::open` (`rs/moq-video/src/encode/backend/nvenc.rs:342`) evaluates `scales: config.resize.is_some() && cuda::scales(&cuda)`.
- `cuda::scales(&cuda)` (`rs/moq-video/src/frame/cuda.rs:96-98`) calls `kernels(ctx)` (`cuda.rs:67-90`), which stores `Arc<Kernels>` in `static KERNELS: OnceLock<Mutex<Loaded>>` (`cuda.rs:68`). `Kernels` holds `CudaFunction`s whose `CudaModule` retains `Arc<CudaContext>`, pinning the primary CUDA context for the entire process lifetime even after the probe encoder or active subscriber's encoder drops.
- `Nvdec` (`rs/moq-video/src/decode/backend/nvdec.rs:157`) and `cuda_vulkan::Importer` (`rs/moq-video/src/frame/cuda_vulkan.rs:24-62`) hold `CudaContext` only per instance (no static cache), which is why non-NVENC transcoders already drop to 0 MiB when idle.
- Every caller of `kernels()` in `rs/moq-video`: `cuda::scales(&cuda)` (`rs/moq-video/src/frame/cuda.rs:96-98`, called by `Nvenc::open` at `rs/moq-video/src/encode/backend/nvenc.rs:342`), `cuda::Frame::scale_into` (`cuda.rs:393`, called by both `cuda::Frame::resize` at `cuda.rs:338-350` for `Surface::resize` and `cuda::Target::fill` at `cuda.rs:674` for NVENC). Keeping a strong `Arc<Kernels>` only on `Nvenc` would cause an NVDEC + software-encode pipeline resizing through `Frame::resize` (`Surface::resize`) to drop and reload the PTX module on every frame.

Implementation guidance:
- Change `static KERNELS` in `rs/moq-video/src/frame/cuda.rs` to store `Weak<Kernels>` (cleaning up dead `Weak` entries on lookup/insert so repeated idle/active cycles never accumulate entries), and retain strong `Arc<Kernels>` references on active scaling owners covering **both** resize paths: the active CUDA frame pool (`cuda::Frames` / `self.buf.pool()` lazily caching `Option<Arc<Kernels>>` on first `scale_into`/`Frame::resize`, keeping kernels alive while NVDEC or pooled CUDA frames resize without NVENC) and active `Nvenc` / `cuda::Target` instances (for NVENC scaling). When the last active encoder, decoder, and CUDA frame pool drop, every `Arc<Kernels>` and `Arc<CudaContext>` drops cleanly and NVIDIA releases the primary context.
- Also avoid compiling/loading CUDA resize kernels during `probe()` (`rs/moq-video/src/encode/encoder.rs:498-509` or `Nvenc::open` when probing an exact-size CPU frame) so an idle transcoder does not even initialize a CUDA resize module at startup; note that weak/scoped retention is still required so a transcoder that serves a subscriber and returns to idle releases its context too.
- Add unit tests verifying that: (1) `Arc<Kernels>` (and its backing context handle) drops when the last holder and frame pool drop; (2) repeated `Frame::resize` calls against an active CUDA frame pool without NVENC reuse the same `Arc<Kernels>` without reloading the PTX module per frame. Verify on an NVIDIA host (if available, or via `moq-video` tests) that idle transcoder VRAM returns to baseline after startup and after subscriber disconnect.

Public API: none. Wire: none.

## Related

- [Release idle GPU resources](/quest/m5/gpu-release.md) - broader deferred GPU lifecycle work
- [NVENC session pooling](/quest/m4/nvenc-pool.md) - distinct session-pooling optimization

## Closes

- [#11161](https://github.com/moq-dev/moq/issues/11161)
