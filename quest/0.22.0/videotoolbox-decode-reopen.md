# [S] Reopen VideoToolbox decoder after session invalidation

## Goal

`moq-video`'s Apple VideoToolbox decoder (`rs/moq-video/src/decode/backend/videotoolbox.rs`) recovers automatically when iOS or macOS invalidates or malfunctions its `VTDecompressionSession` (`kVTInvalidSessionErr` / `-12903` or `kVTVideoDecoderMalfunctionErr` / `-12911`), resuming picture output at the next keyframe instead of failing every subsequent access unit until the caller discards the decoder.

Non-goals: public API or wire changes.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11634](https://github.com/moq-dev/moq/issues/11634)):
- ✅ Reopen the VideoToolbox decoder session on invalidation/malfunction, drain reordered pictures, skip delta frames until the next keyframe, and backport to `release` (rejected: fixing on `main` only without a `release` backport; leaving recovery to callers).

Guidance:

- Mirror the VideoToolbox encoder invalidation recovery landed in [moq-dev/moq#10978](https://github.com/moq-dev/moq/pull/10978) (`rs/moq-video/src/encode/backend/videotoolbox.rs`).
- When `VTDecompressionSessionDecodeFrame` (or its output callback) fails with `kVTInvalidSessionErr` or `kVTVideoDecoderMalfunctionErr`:
  - Drop the invalidated `self.session` and drain `self.reorder` into `self.ready` so pre-invalidation pictures are not held across the break.
  - Record that the decoder awaits a keyframe: a freshly created session has no reference pictures, so skip delta access units cleanly (`Ok(())`) until a keyframe arrives (still capturing any updated parameter sets).
  - If the failing access unit itself is a keyframe (and parameter sets are available), immediately recreate the session from the held parameter sets (`vps`/`sps`/`pps`) and retry that keyframe once; if a newly created session immediately invalidates again, return an error rather than looping.
- Add a macOS unit test in `rs/moq-video/src/decode/backend/videotoolbox.rs` that invalidates a live session mid-stream, verifies a following delta frame does not poison the decoder, verifies the next keyframe and subsequent delta frame decode cleanly (and covers reorder-buffer drain across invalidation), and confirm the test fails with the reopen removed.

Public API: none. Wire: none.

## Hosts

- macos

## Related

- [Port VideoToolbox decoder session reopen to release](/quest/0.22.0/videotoolbox-decode-reopen-port.md) - backports this fix onto `release` and closes `#11634`
