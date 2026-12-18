# [S] Expose decoded source frame and pixel counters on moq_transcode::active

## Goal

`moq_transcode::active` exposes a cheap-to-clone decoded-source counter handle reporting monotonic decoded source frames and pixels (`width * height` per picture) across shared live decodes, on-demand group-fetch decodes, and `Transcoder::decoded()` preview decodes, readable across idle gaps and after source end without creating demand.

Non-goals: adding counter methods directly on `active::Consumer`, counting audio decode work, or creating decode demand when reading counters.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [#12455](https://github.com/moq-dev/moq/issues/12455)):
- ✅ Expose a cheap-to-clone `active::Decoded` (or `active::Source`) handle alongside `Rendition` on `moq_transcode::active` with monotonic decoded source frame and pixel (`width * height`) counters, counting shared live decodes (`feed.rs`), standalone on-demand group-fetch decodes, and `Transcoder::decoded()` preview decodes, readable across idle gaps and after source end without creating demand (rejected: methods directly on `active::Consumer`, excluding `Transcoder::decoded()`).

Context: `moq_transcode::active::Rendition` exposes per-rung encoded output meters (`frames()`, `size()`, `bytes()`) for downstream billing and admission, but decode capacity scales with source resolution and frame rate independent of output rung resolution.

Steps:
- Add a cheap-to-clone `Arc`-backed handle (`active::Decoded`, alongside `Rendition` in `rs/moq-transcode/src/active.rs`) with monotonic `frames(&self) -> u64` and `pixels(&self) -> u64` (summing `u64::from(size.width) * u64::from(size.height)` per decoded video picture so mid-stream source resizes stay exact), guarded by a single lock/atomic structure independent of the cursor.
- Expose a getter for the handle (e.g. `active::Consumer::decoded(&self) -> Decoded`, avoiding collision with `Transcoder::decoded(&self) -> decoded::Consumer` which creates demand) so callers obtain the handle without subscribing to the source or adding demand.
- Record every decoded source video picture in:
  - the shared live video decode loop (`rs/moq-transcode/src/feed.rs`), which covers both live rung demand and `Transcoder::decoded()` preview demand;
  - standalone on-demand group-fetch video decodes (`rs/moq-transcode/src/rung.rs`).
- Add unit tests in `rs/moq-transcode` proving monotonic frame and pixel counts across live rung decodes, mid-stream source resizes, standalone group fetches, `Transcoder::decoded()`-only preview decodes, idle gaps, and post-source-end reads, and asserting holding the handle creates no decode demand.
- Verify `just api-diff --deny rust` (additive public API only).

Public API: additive `moq_transcode::active::Decoded` handle (`frames()`, `pixels()`) and accessor on `moq_transcode::active`. Wire: none.

## Closes

- [#12455](https://github.com/moq-dev/moq/issues/12455)
