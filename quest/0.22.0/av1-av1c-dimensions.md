# [XS] Read AV1 codedWidth and codedHeight from av1C configOBUs in moq-mux

## Goal

`rs/moq-mux/src/codec/av1/mod.rs::config_from_av1c` populates `coded_width` and `coded_height` on the returned `hang::catalog::VideoConfig` whenever `av1C`'s `configOBUs` (`&av1c[4..]`) contains an AV1 sequence header OBU, so AV1 renditions published over Enhanced-RTMP carry their dimensions in `catalog.json` immediately for player rendition selection.

Non-goals: delaying catalog publication until the first keyframe when `configOBUs` is empty; changing in-band `config_from_sequence` behavior or wire formats.

## Plan

Decided 2026-12-31 (maintainer, `/quest-plan` `0.23` audit of [#15082](https://github.com/moq-dev/moq/issues/15082)): ✅ fix ahead of `0.23.0` in `0.22.0` (patch-safe bug fix).

Baseline (`rs/moq-mux/src/codec/av1/mod.rs:64-101`): `config_from_av1c` already inspects `&av1c[4..]` via `color(&av1c[4..])` at line 98, while leaving `coded_width`/`coded_height` `None` (even though `config_from_sequence` in the same module parses dimensions from a sequence header OBU).

Steps:
1. Parse the sequence header OBU in `&av1c[4..]` (reusing the existing sequence-header parser in `rs/moq-mux/src/codec/av1/` without failing if `configOBUs` is empty or lacks a sequence header, and keeping the four-byte `av1C` profile/level/bit-depth/subsampling fields authoritative).
2. Populate `config.coded_width` and `config.coded_height` when the sequence header OBU yields valid dimensions, and update the stale doc comment at `rs/moq-mux/src/codec/av1/mod.rs:69-71`.
3. Add unit tests in `rs/moq-mux/src/codec/av1/` covering:
   - The real 1080p OBS Studio 33.0.0 `av1C` fixture from [#15082](https://github.com/moq-dev/moq/issues/15082) (`81080d000a0e00000042abbfc370087440404049`) asserting `coded_width == Some(1920)` and `coded_height == Some(1080)` (and preserved color/description).
   - A 4-byte `av1C` with empty `configOBUs` (still succeeds with `None` dimensions) and malformed trailing `configOBUs` (never panics).
   - An Enhanced-RTMP/FLV import test verifying the published catalog carries AV1 dimensions.
4. Run `just rs fast moq-mux` and `just check`.

Public API: none. Wire: none.

## Closes

- [#15082](https://github.com/moq-dev/moq/issues/15082)
