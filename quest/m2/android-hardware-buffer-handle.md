# [XS] Return a borrowed NonNull pointer from Android HardwareBuffer::buffer

## Goal

Replace `moq_video::frame::android::HardwareBuffer::buffer()`'s `ndk::hardware_buffer::HardwareBufferRef` return type with a borrowed `NonNull<c_void>` (`AHardwareBuffer*`) valid while the frame is held, matching Apple (`PixelBuffer::buffer`) and Windows (`d3d11::Texture::{texture, device}`) before the `0.22.0` cut.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [#10719](https://github.com/moq-dev/moq/issues/10719)): ✅ land in `m2` before the `0.22.0` cut so `moq-video` never publishes `ndk::hardware_buffer::HardwareBufferRef` in its public API (rejected: deferring to `m3` and breaking Android callers in `0.23.0`).

- In `rs/moq-video/src/frame.rs`, change `HardwareBuffer::buffer(&self)` to return the borrowed `AHardwareBuffer*` as `NonNull<c_void>` (matching [moq-dev/moq#10687](https://github.com/moq-dev/moq/pull/10687) for Apple and Windows). Callers that need it past the frame's lifetime call `AHardwareBuffer_acquire` themselves.
- Update any internal callers and doc comments, and verify compilation with `just rs android`.

## Closes

- [#10719](https://github.com/moq-dev/moq/issues/10719)
