# [S] Fuzz moq-hls export and check moq-mux exporter timestamp casts

## Goal

`moq-hls` export (`render_media` and rendition export) is fuzzed against adversarial publisher catalogs, clocks near `Wall`'s end, and timestamps in the fuzz matrix, and `moq-mux`'s TS, MKV, and FLV exporters replace silent `as u64` timestamp-to-ticks casts with a shared checked conversion.

Non-goals: duplicating `moq-mux` fMP4/MKV/FLV exporter fuzzing (covered by open PR #12373 / fuzz-e2ee-rtmp-js) or MPEG-TS adapter fuzzing (covered by [ts-verify/fuzz](/quest/0.22.x/ts-verify/fuzz.md)).

## Plan

Decided 2026-12-17 (maintainer, `/quest-import` of [moq-dev/moq#12310](https://github.com/moq-dev/moq/issues/12310)): ✅ rescope `#12310` to the uncovered remainder beyond open PR #12373 (`mux_export`) and [ts-verify/fuzz](/quest/0.22.x/ts-verify/fuzz.md): fuzz `moq-hls` export (`render_media` and rendition export) and replace silent `as u64` timestamp-to-ticks casts across `moq-mux` TS, MKV, and FLV exporters with a shared checked conversion (rejected: fold only `to_ticks`, Close).

Implementation guidance:
- **`moq-hls` export fuzz target**:
  - Following the workspace pattern (`fuzz/Cargo.toml`), add a crate-local `rs/moq-hls/src/fuzz.rs` module (feature-gated under `_fuzz` so it can call crate-internal `export::playlist::render_media` at `rs/moq-hls/src/export/playlist.rs:67` and rendition export directly without widening public API) plus a thin shim under `fuzz/fuzz_targets/moq-hls/` and `fuzz/Cargo.toml`. Feed arbitrary publisher catalogs (renditions, bitrates, clocks near `Wall`'s limits) and adversarial frame sequences (arbitrary timestamp values/scales, keyframes, sizes).
  - Register the target in the Weekly fuzz matrix (`.github/workflows/suite-weekly.yml:564`) and replay committed regressions under `rs/moq-hls/fuzz/regressions/` in `just check` (including a seed near `Wall`'s upper bound so the earlier `Wall + Duration` release panic class stays covered).
- **Shared checked timestamp-to-ticks conversion in `moq-mux`**:
  - Replace silent `as u64` timestamp truncations in `rs/moq-mux/src/container/ts/export.rs` (`to_ticks` at line 5326 and tick casts), `rs/moq-mux/src/container/mkv/export.rs` (lines 217, 235, 262), and `rs/moq-mux/src/container/flv/export.rs` (line 611) with a single shared checked conversion helper that returns a structured error on overflow.
  - Add unit tests verifying extreme timestamps near `u64::MAX` return errors cleanly instead of silently truncating or panicking.

Public API: none. Wire: none.

## Closes

- [#12310](https://github.com/moq-dev/moq/issues/12310)

## Related

- [Fuzz MoQ MPEG-TS catalog, passthrough, MPTS, and export surfaces](/quest/0.22.x/ts-verify/fuzz.md) - covers MPEG-TS export fuzzing
