# [S] Carry signed decode times through inferred DecodeClock for TS and MKV exports

## Goal

An inferred-reorder rendition presenting from PTS 0 exports its leading pictures at true frame-period decode cadence in both MPEG-TS (T-STD exact) and Matroska once [PR #12324](https://github.com/moq-dev/moq/pull/12324) lands.

Non-goals: modifying the placed-PES `unwrap_pts` path in `rs/moq-mux/src/container/ts/export.rs` (explicitly excluded without evidence of negative placed-PES inputs) or changing public APIs or wire formats.

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12379](https://github.com/moq-dev/moq/issues/12379)): ✅ narrow strictly to inferred `DecodeClock` (once [PR #12324](https://github.com/moq-dev/moq/pull/12324) lands), carrying signed or offset decode times into both MPEG-TS (T-STD exact) and Matroska exports so undeclared-reorder streams starting at PTS 0 keep true frame-period DTS spacing, explicitly excluding speculative placed-PES work (rejected: including placed-PES investigation, Close).

[PR #12324](https://github.com/moq-dev/moq/pull/12324) carries signed decode times (down to `-MAX_REORDER` via `EARLIEST_DTS` and `Schedule::origin`) through MPEG-TS export for **declared** renditions (catalog `reorder`). However, the inferred clock `DecodeClock::pop` (`rs/moq-mux/src/container/decode.rs`) still computes `dts = slot.saturating_sub(self.delay)`, clamping leading pictures of undeclared-reorder renditions starting at PTS 0 to DTS 0 and 1 tick apart instead of stepping a frame period before zero.

Approach:
- Update `DecodeClock` (`rs/moq-mux/src/container/decode.rs`) to return signed (or common-offset, bounded by `MAX_REORDER`) decode times without clamping at zero, keeping `decode.rs` self-contained so the standalone `decode_clock` bench continues compiling cleanly.
- Wire the signed/offset decode times from `DecodeClock` into:
  - MPEG-TS export (`rs/moq-mux/src/container/ts/export.rs`), reusing [PR #12324](https://github.com/moq-dev/moq/pull/12324)'s `EARLIEST_DTS` / `Schedule::origin` machinery while leaving the placed-PES `unwrap_pts` path untouched.
  - Matroska export (`rs/moq-mux/src/container/mkv/export.rs`), handling negative/offset decode times cleanly for cluster/block ordering and timestamps.
- Add unit and compliance tests for an inferred-reorder B-frame stream presenting from PTS 0 in both MPEG-TS (verifying T-STD exactness via `test/ts/compliance.py` and frame-period leading DTS spacing) and Matroska.

Public API: none. Wire: none.

## Closes

- [#12379](https://github.com/moq-dev/moq/issues/12379)
