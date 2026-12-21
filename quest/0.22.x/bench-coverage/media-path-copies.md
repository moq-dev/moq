# [M] Benchmark LOC, FLV, H.265, AV1, TS passthrough, and MKV export media paths

## Goal

Add focused `swole` media-path benchmarks with per-frame allocation and byte-copy reporting covering LOC, FLV import, H.265 import, AV1 import, MPEG-TS passthrough, and MKV export using real repository fixtures where available, and optimize only copy or allocation costs proven above measurement noise.

Non-goals: per-keyframe copies in `find_sps` / `find_sequence_header` and `moq-archive` `Object::encode` (already measured and excluded by the 0.22.x performance audit), speculative optimizations without before/after benchmark evidence, or public API/wire changes.

## Plan

Decided 2026-12-20 (maintainer, `/quest-import` of [#12754](https://github.com/moq-dev/moq/issues/12754)):

- ✅ Plan media-path copy benchmarks: measure LOC, FLV, H.265, AV1, TS passthrough, and MKV export with real fixtures and per-frame allocation/byte counters, then optimize only costs that exceed measurement noise (rejected: skipping per-container copy benchmarks until a specific path bottlenecks; optimizing speculatively without benchmarks).

Follows [Non-browser benchmark coverage](/quest/0.22.x/bench-coverage/README.md) conventions (verify complete output, keep setup/fixture generation outside timed calls, workspace-unique `[[bench]]` target name wired into Nightly); per the 2026-12-20 maintainer pick, this quest also lands fixes for copy/allocation sites proven above measurement noise in the same PR.

- **Benchmarks to add/extend in `rs/moq-mux/benches/`** (setting `items` = frames and/or `bytes` = payload bytes so `swole`'s built-in allocation count and allocated bytes per frame/byte directly expose copies across payload sizes):
  - **LOC (`rs/moq-mux/src/container/loc/mod.rs:43`, `rs/moq-mux/src/container/loc/frame.rs:147`)**: sweep payload size (with and without timescale) over the public `loc::encode` (currently allocates separate `props` and `out` `BytesMut` buffers) and `loc::decode` re-exports, asserting round-trip equality.
  - **FLV import (`rs/moq-mux/src/container/flv/import.rs:307-320,648,701`)**: benchmark `flv::Import::decode` on real repository fixtures (`rs/moq-mux/src/container/ts/test_data/he_aac.flv`, `he_aac_v2.flv`) plus frame-size-swept FLV video tags to expose the double tag-body copy (`Bytes::copy_from_slice` on the tag body, then again on the codec payload).
  - **H.265 and AV1 import (`rs/moq-mux/src/codec/h265/import.rs:306`, `rs/moq-mux/src/codec/av1/import.rs:284`)**: cover both codecs beside existing H.264 `annexb_import` using real streams extracted in setup from `rs/moq-mux/src/container/ts/test_data/poc-hevc.ts` (H.265 Annex-B) and `rs/moq-mux/src/container/fmp4/test_data/av1.mp4` (AV1 OBUs), verifying published frames and per-frame allocations/bytes.
  - **MPEG-TS passthrough (`rs/moq-mux/src/container/ts/passthrough.rs:106`)**: benchmark `ts::Passthrough` on real TS fixtures (`rs/moq-mux/src/container/ts/test_data/bbb5s_cbr.ts`, `poc-avc.ts`), distinct from `containers.rs`'s CMAF passthrough cases, asserting byte-identical output from the first group onward.
  - **MKV export (`rs/moq-mux/src/container/mkv/export.rs:346,349,370-375`)**: extend `rs/moq-mux/benches/export.rs` (or cover in a dedicated workspace-unique bench target alongside the paths above) with payload-size-swept MKV export cases backed by real fixture payloads (such as `rs/moq-mux/src/container/mkv/test_data/opus.webm` and multi-frame video payloads) reporting `items` and `bytes` so the three payload copies (`encode_simple_block_body` -> `self.body.extend_from_slice` -> `ClusterBuilder::finish`) show up in allocated bytes per payload byte.
- **Measure-then-optimize gate**:
  - Run baseline `swole` measurements recording per-frame time, allocation count, and allocated bytes for every path above, and include the table in the PR body.
  - Optimize only copy/allocation sites proven above measurement noise (e.g., single-buffer LOC encode, avoiding redundant `Bytes::copy_from_slice` in FLV import, or writing SimpleBlocks directly into the cluster buffer in MKV export) and verify with paired before/after `swole` runs (plus instruction counts where wall-clock noise obscures the delta). Leave sites within noise unchanged and note their measured baseline.
- **Wiring & verification**:
  - If adding a new `[[bench]]` target (e.g., `mux_media_paths`), give it a workspace-unique name in `rs/moq-mux/Cargo.toml` and wire it into `sh/gh/nightly.sh` (`rust-shared` or `rust-extra`), `sh/gh/nightly.test.py`, and `bench/README.md`.
  - Run `cargo test -p moq-mux`, run every new/modified bench target with `--test`, and verify paired before/after `swole` results for any optimization landed.

Public API: none. Wire: none.

## Closes

- [#12754](https://github.com/moq-dev/moq/issues/12754)

## Related

- [Performance audit](/quest/0.22.x/audit-perf.md) - originated the media-path copy follow-ups
