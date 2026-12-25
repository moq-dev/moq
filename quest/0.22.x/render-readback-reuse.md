# [S] Reusable CPU readback buffers

## Goal

A `moq_video::render::readback` consumer can supply an existing buffer to reuse across frames so steady-state CPU readback allocates nothing per frame, while keeping `Pending::wait` unchanged for existing callers.

Non-goals: changing `Readback::DEPTH`, `Exporter` command-buffer batching (tracked in [Batched GPU export and Vulkan GPU timeline signaling](/quest/0.22.x/render-batched-export.md)), or changing `Rgba` / `Surface` ownership semantics.

## Plan

Decided 2026-12-24 (maintainer, `/quest-import` of [moq-dev/moq#13820](https://github.com/moq-dev/moq/issues/13820)): ✅ narrow `#13820` to two quests ([Batched GPU export and Vulkan GPU timeline signaling](/quest/0.22.x/render-batched-export.md) and reusable CPU readback buffers, this quest), dropping Vulkan NV12 output, single-pass Metal NV12, `LoadOp::DontCare`, Direct3D fences/query reuse, and rendering directly into export slots (rejected: keeping single-pass NV12/DX12 in scope; doing readback reuse only).

Today `Pending::wait` in `rs/moq-video/src/render/readback.rs:133-159` allocates a fresh `Vec::with_capacity(width * self.size.height as usize)` on every frame (~8.3 MB at 1080p, ~33.2 MB at 4K) while unpadding rows from the mapped staging buffer.

- **Additive buffer-reuse API (`rs/moq-video/src/render/readback.rs`)**:
  - Add an additive method on `readback::Pending` (e.g. `wait_into(self, dst: &mut Vec<u8>) -> Result<(), Error>`) that maps and waits on the staging buffer, clears `dst`, reserves `width * height * 4` bytes without shrinking existing capacity, copies each unpadded row into `dst`, and unmaps the staging buffer.
  - Implement `Pending::wait` on top of `wait_into` with a fresh `Vec` wrapped in `Rgba::new`, preserving existing behavior and error cleanup (`self.mapping` remains `true` on any failure before `unmap()` so `Drop` discards the staging buffer instead of returning a mapped buffer to `pool.free`).
  - Leave `Exporter`'s `Route::Readback` path in `rs/moq-video/src/render/export.rs` working cleanly (and reuse a scratch `Vec<u8>` if convenient, since `Surface::rgba` borrows `&[u8]`).
- **Validation**:
  - Add a GPU test (`just rs render-sw`) exercising `wait_into` across multiple frames on a non-256-byte-aligned width (such as `60x32` for row unpadding), verifying pixel values match `wait` and that `dst.as_ptr()` and `dst.capacity()` do not change after the first frame.

Public API: additive in `moq-video` (`render` feature, `0.22.x`). Wire: none.

## Related

- [Batched GPU export and Vulkan GPU timeline signaling](/quest/0.22.x/render-batched-export.md) - sibling quest from `#13820` that owns `## Closes` for `#13820`
- [Bump workspace wgpu to 31](/quest/0.23/wgpu-31.md) - updates `readback.rs` for `Queue::submit` returning `Option`
