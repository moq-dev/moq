# [L] Align moq-mux, moq-audio, moq-video, and moq-transcode breaking APIs

## Goal

`moq-mux`, `moq-audio`, `moq-video`, and `moq-transcode` remove private and third-party error leaks, resolve `Kind`/`Backend` and `Container` name collisions, replace `Timestamp`-as-duration abuses with `Duration`, and align `moq-video` with `moq-audio` before `0.22.0`.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` of the pre-`0.22.0` API audit):

- ✅ Take all `moq-mux`, `moq-video`, `moq-audio`, and `moq-transcode` breaking API fixes in `m2`, including `Container` renames and `Frame::new` argument order (rejected: keeping `Container` names / `Frame::new` order; taking only leaks and `Kind -> Backend`).
- Non-breaking correctness fixes (`moq_mux::sync::Producer` duplicate-`Kind` clobbering, `Guard::drop` unwind/error behavior, `moq_audio::Error::Misaligned` unit mismatch) live in [api-audit-rust-and-ffi-fixes](/quest/m3/api-audit-rust-and-ffi-fixes.md) in `m3`.

Changes:

1. **Remove leaked error/module types:**
   - `rs/moq-mux/src/error.rs`: remove unnameable `crate::codec::legacy::Error` from `moq_mux::Error::Legacy` (either fold/replace or expose cleanly).
   - `rs/moq-video/src/error.rs`: remove `anyhow::Error` from `Error::Render` / `Error::Codec` and remove `impl From<anyhow::Error> for Error` (matching `moq-audio::Error`).
   - `rs/moq-video/src/capture/mod.rs`: stop making `portal` `pub mod` under `cfg(test)` on non-Linux targets (use `pub(crate)` under `test`).
2. **Align `moq-video` and `moq-audio`:**
   - Rename `moq_video::{encode,decode}::Kind` to `Backend` (matching `moq_audio::{encode,decode}::Backend` and eliminating the clash with `moq_audio::encode::Kind`).
   - Add `#[non_exhaustive]` and `#[derive(Debug)]` to `moq_video::decode::Read` (and its variants), plus `#[derive(Debug)]` on `moq_video::Frame` and `moq_video::convert::Rgba`.
   - Implement `Display` and `FromStr` on `moq_video::encode::Codec` (matching `moq_audio::encode::Codec`).
   - Add `options()`, `max_delay()`, and `set_max_delay()` to `moq_video::decode::Consumer`, and align `moq_video::encode::Capture` with `moq_audio::encode::Capture` (nested `Options`, `retain` vs `on_demand`).
   - Make `moq_audio::Layout::Discrete(NonZeroU32)` reject zero at construction.
   - Align `moq_audio::Frame::new`, `moq_video::Frame::new`, and `moq_video::encode::Encoded::new` argument order with their struct fields `(timestamp, ...)`.
3. **Replace `Timestamp` used as a duration:**
   - Replace `moq_net::Timestamp` duration/delay fields (`moq_mux::container::Frame::duration`, `Read::Gap { duration }`, `Producer::reorder(delay)`, and `moq_{audio,video}::decode::Read::Gap { duration }`) with `std::time::Duration`.
4. **Resolve `Container` name collisions and `moq-transcode` shape:**
   - Rename `moq_mux::catalog::hang::Container` (e.g. `Wire`) and `moq_mux::import::Container` (e.g. `Demuxer`) so four public types no longer share the name `Container`.
   - Nest `moq_transcode::Config` by role (`decoder`, `encoder`, `resize`) instead of scattering three `Device` fields, derive `Clone` on `moq_transcode::Error` and `Debug, Clone` on `active::Update`, and use `moq_net::bandwidth::Rate` in `ladder::Error`.

Public API: breaking in `moq-mux`, `moq-audio`, `moq-video`, and `moq-transcode`. Wire: none.

## Related

- [Non-breaking Rust and FFI fixes from the pre-0.22 API audit](/quest/m3/api-audit-rust-and-ffi-fixes.md) - `sync::Producer`, `Guard::drop`, `Error::Misaligned`
