# [M] Direct planar GPU Importer and shared completion

## Goal

An application can import a `Frame` via an additive `moq_video::render` `Importer` / `Imported` API that returns plane texture views, layout, color conversion (plus the exported YUV-to-RGB WGSL shader function and uniform struct), and an opaque cloneable keepalive, then sample and draw many video sources in its own pass and submit with no per-source intermediate RGBA texture, GPU submit, or completion thread. `Renderer` is rebuilt on top without breaking `rs/moq-cli/src/play/window.rs` or existing `Renderer` callers.

Non-goals: caching imported view wrappers across frames (unmeasured and requires stable buffer identity), Direct3D11 import (tracked in [Direct3D11 render import](/quest/0.24/render-d3d11.md)), or replacing the Linux completion worker with plain `queue.on_submitted_work_done`.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13819](https://github.com/moq-dev/moq/issues/13819)): ✅ expose additive `Importer` and `Imported` types returning plane views, layout, color conversion, YUV-to-RGB shader/uniforms, and an opaque cloneable keepalive (not literal `Arc<Keepalive>`), rebuilding `Renderer` on top and dropping unmeasured view-wrapper caching (rejected: internal sharing inside `Renderer` only; closing).

Today `rs/moq-video/src/render/renderer.rs:84-97` stores platform import state, output texture, and Linux `Completion` per `Renderer`, and `renderer.rs:117-172` spawns one `moq-video-gpu-completion` OS thread per `Renderer` even when drawing only CPU frames. `rs/moq-video/src/render/source.rs` already separates `Source` (layout, `color`, three `wgpu::TextureView`s, keepalive) from `Cache` (one CPU upload `Planes` set and macOS `CVMetalTextureCache`). The primary consumer is `moq-dev/studio` (`rs/moq-scene/src/compositor.rs:1434-1446`, downstream alignment tracked in [moq-dev/studio#424](https://github.com/moq-dev/studio/issues/424)).

- **Shared `Importer` and single completion worker**:
  - Share platform import state (such as macOS/iOS `CVMetalTextureCache`) and **one** Linux completion worker per `Importer` (spawned lazily on first keepalive or once on `Importer`, never per stream). Keep `Importer: Send`.
  - Keep the dedicated Linux completion worker calling `device.poll(Wait { submission_index })`; do **not** replace it with plain `queue.on_submitted_work_done`, which only fires when later submits or polls run and would leak PipeWire buffers while an app is idle.
  - Expose a completion registration method on `Importer` so a compositor can retain an imported frame's keepalive on a layer across multiple ticks AND clone it into each submitted draw's completion wait, releasing the producer lease only after both the layer replaces the frame and every GPU submission reading it retires.
- **Per-stream CPU upload planes**:
  - Keep `Surface::I420` CPU upload `Planes` owned **per stream** (e.g. a lightweight per-stream upload state passed to `Importer`), never shared across sources in a batch: `queue.write_texture` lands before the batched draw executes, so sharing one upload texture set across multiple CPU sources in the same submit would overwrite earlier frames with the last frame.
- **`Imported`, `Layout`, opaque keepalive, and shader/uniform exports**:
  - Expose `Imported` with the plane `wgpu::TextureView`s, public `Layout` (`Rgba`, `Nv12`, `I420`; `#[non_exhaustive]`), resolved `Option<Color>`, and an opaque cloneable keepalive handle (`Clone + Send + Sync`, wrapping the shared lease internally rather than exposing `Arc<Keepalive>`).
  - Document and encode the packed DMA-BUF alpha contract (`rs/moq-video/src/render/dmabuf.rs:124-125`): `XRGB8888`, `ARGB8888`, `XBGR8888`, and `ABGR8888` all import as packed `Rgba` and the shader treats them as opaque (`alpha = 1.0`).
  - On Metal (`rs/moq-video/src/render/metal.rs:182-194`), `CVMetalTexture` is already held by wgpu's texture drop callback, so Metal returns no extra keepalive (or a no-op keepalive).
  - Export the YUV-to-RGB WGSL shader function/snippet (from `rs/moq-video/src/render/shader.wgsl`) and uniform struct/builder (from `rs/moq-video/src/render/color.rs`) so callers share the exact BT.601/BT.709 and limited/full color math without duplicating it.
  - Preserve the fail-loud rule (#6806): unimportable GPU frames (unsupported surface kind, unsupported format, or missing `VULKAN_EXTERNAL_MEMORY_DMA_BUF`) must return an error naming `render::output(&device)`, never silently download to CPU.
- **Rebuild `Renderer` on top**:
  - Implement `Renderer` using `Importer` plus its own per-stream CPU upload planes, keeping `Config`, `Renderer::new`, `Renderer::render`, `output`, and `request_device` unchanged so `rs/moq-cli/src/play/window.rs` and existing callers need no edits.
- **Validation**:
  - Compile-time `Send`/`Sync` checks on `Importer`, `Imported`, the opaque keepalive, and `Renderer`, plus unit tests for the exported color uniform/WGSL helpers.
  - GPU tests (`just rs render-sw`): two CPU I420 streams uploaded and drawn in one batched submit verifying neither overwrites the other; multi-tick keepalive test verifying release waits until both the caller's retained clone drops and the submitted GPU work completes; unimportable GPU frame refusal; and existing `Renderer` tests passing unchanged.

Public API: additive in `moq-video` (`render` feature, `0.22.x`). Wire: none.

## Related

- [Direct3D11 render import](/quest/0.24/render-d3d11.md) - Windows GPU surface import stays there
- [Bump workspace wgpu to 31](/quest/0.23/wgpu-31.md) - updates `moq-video/render` for wgpu 31
- [VA-API encodes an external Vulkan image](/quest/parked/vaapi-vulkan-import.md) - adjacent Vulkan/DMA-BUF interop
- [Batched GPU export and Vulkan GPU timeline signaling](/quest/0.22.x/render-batched-export.md) - egress half of the batched `moq-video` GPU pipeline

## Closes

- [#13819](https://github.com/moq-dev/moq/issues/13819)
