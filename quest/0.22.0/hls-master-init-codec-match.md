# [S] Align HLS master CODECS with served fMP4 sample entries

## Goal

Each HLS master playlist variant advertises a `CODECS` entry whose fourcc matches the `stsd` sample entry in the fMP4 init segment `moq-hls` actually serves (advertising `avc1.*` when `moq-mux` synthesizes an `avcC` record and strips in-band parameter sets, preserving profile, constraints, and level), H.265 `hvc1`/`hev1` handling is consistent between `moq-mux` and `moq-hls`, and `moq-hls` conformance tests verify master-`CODECS` vs. served-init `stsd` parity.

Non-goals: switching `moq-mux` to emit `avc3` sample entries for synthesized streams, or changing catalog codec strings on the MoQ wire.

## Plan

Decided 2026-12-28 (triage, `/quest-import`): ✅ derive the HLS master playlist's `CODECS` value from the sample entry `moq-mux`'s fMP4 muxer actually serves, and audit/align H.265 `hvc1`/`hev1` across `moq-mux` and `moq-hls` (rejected: emitting `avc3` sample entries from `moq-mux`, which worsens Safari/HLS compatibility and breaks existing SPS/PPS stripping).

### Root cause

- `rs/moq-mux/src/container/fmp4/muxer.rs:70-100` calls `build_video_transform` (`rs/moq-mux/src/container/source.rs:1357-1367`), which selects `VideoTransform::Avc1` for H.264 and `VideoTransform::Hvc1` for H.265 whenever `config.description` is `None` or empty, stripping in-band parameter sets from samples and synthesizing `avcC`/`hvcC` from the first keyframe.
- `rs/moq-mux/src/container/fmp4/mod.rs:747-788`:
  - H.264 (lines 751-766) emits `mp4_atom::Avc1` when `description` was synthesized from the bitstream (emitting `Avc3` only when `h264.in_band` is true and the record came from the catalog or has empty parameter-set lists).
  - H.265 (lines 772-787) emits `mp4_atom::Hev1` solely on `h265.in_band` even when `VideoTransform::Hvc1` stripped parameter sets into a synthesized `hvcC` record.
- `rs/moq-hls/src/export/rendition/config.rs:401` copies `config.codec.to_string()` verbatim (`avc3.*` / `hev1.*`), and `rs/moq-hls/src/export/listing.rs:143` passes that string into `master::VideoVariant::new`, causing Apple `mediastreamvalidator` MUST-fix error `535050` when the init segment contains `avc1`.

### Changes

1. **Audit and align H.264 and H.265 sample-entry selection in `moq-mux`**:
   - Bring H.265 in `rs/moq-mux/src/container/fmp4/mod.rs:772-787` in line with H.264 (lines 751-766): emit `Hvc1` when `VideoTransform::Hvc1` synthesized a non-empty `hvcC` from the bitstream and stripped in-band parameter sets, reserving `Hev1` for in-band streams whose samples retain parameter sets (catalog record or empty parameter-set arrays).
   - Provide a single source of truth for the served HLS/RFC 6381 codec string matching the fMP4 sample entry (handling synthesized `avc1`/`hvc1`, catalog-record `avc3`/`hev1`, and `CatalogContainer::Cmaf` passthrough) without breaking `moq-mux`'s published `0.22.0` API.
2. **Advertise the served codec string in `moq-hls`**:
   - Update `rs/moq-hls/src/export/rendition/config.rs:401` (and any listing/variant path feeding `rs/moq-hls/src/export/listing.rs:143`) to advertise the derived codec string so `avc3.PPCCLL` becomes `avc1.PPCCLL` (and `hev1.*` becomes `hvc1.*`) whenever `moq-mux` serves an `avc1`/`hvc1` init segment, while preserving profile, constraints, level, and non-H.264/H.265 codecs verbatim.
3. **Conformance and unit tests**:
   - Add tests in `rs/moq-hls/tests/integration/conformance.rs` and/or `rs/moq-hls/src/export/tests.rs` parsing both the master playlist's `CODECS` attribute and the served init segment's `moov.trak[0].mdia.minf.stbl.stsd` sample-entry fourcc for H.264 (`avc3` in-band without description, `avc3` with catalog description, `avc1` with description) and H.265 (`hev1` in-band without description, `hvc1` with description), asserting exact parity.
   - Add a `moq-mux` unit test covering H.265 synthesized `hvc1` vs. in-band `hev1` sample-entry selection.
   - Run `just check`.

Public API: none (keep any shared helper internal/additive under `0.22.0`). Wire: none.

## Closes

- [#14823](https://github.com/moq-dev/moq/issues/14823)
