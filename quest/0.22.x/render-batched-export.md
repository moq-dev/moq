# [M] Batched GPU export and Vulkan GPU timeline signaling

## Goal

An application can include every rendition's export (and CPU readback) in its own single `queue.submit()` by receiving export command buffers and turning its `wgpu::SubmissionIndex` into a `Pending` (returning slots unchanged if never submitted), and on Linux Vulkan the GPU signals the encoder's timeline semaphore without a host `device.poll(Wait)`. Existing `Exporter::copy` and `Readback::copy` callers remain unchanged.

Non-goals: `Exporter::encode_into(&mut wgpu::CommandEncoder)` (conflicts with Vulkan ownership barriers), Vulkan NV12 output (breaks exhaustive `frame::vulkan::Format`), single-pass Metal NV12 (rejected by wgpu render-pass attachment size mismatch and `R8`/`RG8` lacking storage flags; unmeasured), `LoadOp::DontCare` (`unsafe`, unmeasured), Direct3D12/11 fence or query reuse (separate Windows work, unmeasured), or rendering directly into export slots (withdrawn).

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13820](https://github.com/moq-dev/moq/issues/13820)):

- **Export batching shape**: ✅ return command buffers for the caller's single `queue.submit()` and signal Vulkan video encoders on the GPU via timeline semaphore without a host wait, updating downstream `moq-dev/studio` (`quest/m1/perf/{pin-batched-export,single-submit-export-pipeline}.md` from [moq-dev/studio#415](https://github.com/moq-dev/studio/pull/415), tracked in [moq-dev/studio#424](https://github.com/moq-dev/studio/issues/424)) accordingly (rejected: `encode_into(&mut CommandEncoder)`, which conflicts with Vulkan image ownership barriers; keeping the Vulkan host wait).
- **Scope narrowing**: ✅ narrow `#13820` to two quests (this batched GPU export quest and [Reusable CPU readback buffers](/quest/0.22.x/render-readback-reuse.md)), dropping Vulkan NV12 output, single-pass Metal NV12, `LoadOp::DontCare`, Direct3D fences/query reuse, and rendering directly into export slots (rejected: keeping single-pass NV12/DX12 in scope; doing readback reuse only).

### Why command buffers instead of `&mut CommandEncoder`

In `rs/moq-video/src/render/export/vulkan.rs:236-306` and `vulkan.rs:600-627` (`ownership`), `Export::copy` builds up to three command buffers: an acquire barrier (`VK_QUEUE_FAMILY_EXTERNAL -> self.family`) for reused slots, the compute copy pass, and a release barrier (`self.family -> VK_QUEUE_FAMILY_EXTERNAL`). Because `wgpu` inserts its own layout barriers ahead of a caller's command buffer, a reused slot's acquire barrier MUST live in a preceding command buffer before `wgpu`'s copy command buffer runs. Returning command buffers lets the caller submit compositing, scaling, and every rendition's export command buffers in order in one `queue.submit(...)`.

### Batched command-buffer API (`export.rs`, `readback.rs`, `export/{vulkan,metal,dx12}.rs`)

- Add an additive staged/prepared export API on `Exporter` (and matching staged path on `Readback` for `Route::Readback` and direct readback batching):
  - Validate the input texture, reserve a slot (`Ok(None)` when every slot is busy), and record the route's command buffer(s) without calling `queue.submit`.
  - Return the command buffer(s) alongside an unsubmitted handle that converts into `Pending` once the caller supplies the `wgpu::SubmissionIndex` returned by its `queue.submit(...)`.
  - **Cancel-safety**: dropping the unsubmitted handle without submitting returns the reserved slot unchanged to the pool (leaving Vulkan `target.released` untouched, returning the readback staging buffer to `pool.free`, and releasing Metal/DX12 slots cleanly) so an aborted tick never leaks slots or advances a timeline.
  - Rebuild `Exporter::copy` (and `Readback::copy`) on top of the prepared path so single-call callers keep identical behavior.

### Vulkan GPU-side timeline signaling (`rs/moq-video/src/render/export/vulkan.rs`)

Today `Copy::wait` (`vulkan.rs:518-545`) blocks on `finish(device, submission)` (`device.poll(Wait)`) and then calls `vkSignalSemaphore` from the host.

- In `wgpu` 30.0.2 (`wgpu-hal/src/vulkan/mod.rs:1420-1423`, `:1430-1441`, `:1524`), `hal::vulkan::Queue::add_signal_semaphore` attaches timeline signal semaphores consumed by the next `queue.submit(...)` on that queue, with strict submission ordering across submits on the same queue.
- Because another thread's submit on a shared `wgpu::Queue` can consume pending signal semaphores if registered before the caller's submit, queue the timeline signal(s) **after** the caller submits the export command buffers (either per prepared export or batched once per tick after `queue.submit`), ordered strictly behind the export submission on the same queue.
- Verify against `wgpu` 30.0.2 and on real Vulkan hardware whether an empty `queue.submit([])` actually calls `vkQueueSubmit` with the pending `add_signal_semaphore` entries; if `wgpu` short-circuits empty submits without invoking HAL submit, submit a minimal no-op command buffer instead.
- Update `Target::drop` (`vulkan.rs:77-80`) and device-lost cleanup: `Target::drop` currently assumes `target.semaphore` is only host-signalled. With GPU-side signaling, teardown (including dropped/unpublished copies and device-lost errors) must ensure any queued GPU signal referencing `target.semaphore` has retired before `vkDestroySemaphore`.
- Once the GPU signal is queued, Vulkan `Pending::wait` publishes the `Slot` and returns `Surface::Vulkan` immediately without calling `device.poll(Wait)`, letting the hardware encoder wait on `timeline.ready` on the GPU.

### Validation

- GPU tests (`just rs render-sw`): batch multiple `Exporter`s into one `queue.submit()`, verify outputs match `Exporter::copy`, and verify dropping an unsubmitted prepared export returns its slot to the pool without shrinking `Exporter::DEPTH`.
- Hardware Vulkan tests (`just rs gpu`, `just rs nvidia`): verify the exported timeline semaphore reaches `timeline.ready` on the GPU without a host wait in `Pending::wait`, verify multi-frame slot reuse with NVENC / Vulkan Video, and verify teardown/drop leaves no semaphore-in-use validation errors.

Public API: additive in `moq-video` (`render` feature, `0.22.x`). Wire: none.

## Required

- [Reusable CPU readback buffers](/quest/0.22.x/render-readback-reuse.md) - both quests touch `rs/moq-video/src/render/readback.rs`, and downstream `moq-dev/studio` waits on `#13820` closing for both batched export and pooled readback

## Related

- [Bump workspace wgpu to 31](/quest/0.23/wgpu-31.md) - `Queue::submit` returns `Option` in wgpu 31
- [Make Vulkan Slot::new and Slot::publish unsafe](/quest/0.23/vulkan-slot-unsafe.md) - marks `Slot::new` and `Slot::publish` `unsafe` in `export/vulkan.rs`
- [Direct planar GPU Importer and shared completion](/quest/0.22.x/render-planar-import.md) - ingest half of the batched `moq-video` GPU pipeline

## Closes

- [#13820](https://github.com/moq-dev/moq/issues/13820)
