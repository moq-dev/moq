# [L] Advertise HE-AAC (SBR/PS) in the TS importer's catalog

## Goal

`moq-mux`'s MPEG-TS importer detects implicit SBR/PS in ADTS AAC streams and advertises the decoded output `sample_rate`, channel layout, and explicit SBR/PS `AudioSpecificConfig` `description` per `hang`'s decoded-output-rate rule, so HE-AAC-capable decoders (browsers/WebCodecs, AudioToolbox, Media Foundation) play broadcast ADTS HE-AAC at full bandwidth and stereo.

Non-goals: changing non-TS importers, adding public API, or implementing software HE-AAC decoding in `symphonia`.

## Plan

Follow-up from [moq-dev/moq#10837](https://github.com/moq-dev/moq/pull/10837#issuecomment-7468790864).

Decided 2026-12-11 (maintainer, `/quest-import` of [#10905](https://github.com/moq-dev/moq/issues/10905)): ✅ advertise explicit SBR/PS in catalog `description` (`audioObjectType` 5 or 29 / backward-compatible sync-extension form) alongside the doubled output `sample_rate` and PS stereo `channel_count`, matching fMP4/CMAF behavior and `hang`'s decoded-output-rate rule, accepting that `moq-audio`'s `symphonia` backend rejects explicit HE-AAC configs until software HE-AAC decoding lands (rejected: closing as not worth the parser/fuzz surface; blocking this quest on software HE-AAC decoding first).

Implementation steps:
- In `rs/moq-mux/src/container/ts/import.rs` (and `rs/moq-mux/src/codec/aac/`), parse AAC raw data blocks (`SCE`/`CPE`/`FIL`) from incoming ADTS frames far enough to reach `FIL` elements and detect `EXT_SBR_DATA` / PS (note: ISO 14496-3 `SCE`/`CPE` elements carry no length prefix, so reaching a trailing `FIL` requires skipping `individual_channel_stream` section data, Huffman-coded scale factors, and spectral data, or reusing an existing pure-Rust AAC bitstream reader if available; treat all bitstream input as hostile and strictly bounded).
- Emit the decoded output `sample_rate` (doubled for SBR), stereo `channel_count` for PS, and an explicit SBR/PS `AudioSpecificConfig` `description` in the `hang` audio catalog (updating the catalog if SBR/PS appears in the initial ADTS frame(s) before or when publishing).
- Document in `moq-audio` / TS importer notes that LC-only software decoders (`symphonia`) refuse explicit HE-AAC renditions (consistent with fMP4/CMAF HE-AAC) until software HE-AAC decoding is available.
- Cover implicit SBR, implicit PS, plain AAC-LC, and malformed/truncated ADTS/raw-data-block payloads with unit tests and fuzz coverage (`rs/moq-mux/fuzz`).

Public API: none. Wire: none.

## Closes

- [#10905](https://github.com/moq-dev/moq/issues/10905)

## Related

- [Evaluate and adopt rusty_aac and oxideav-ac3 in moq-audio for Linux audio transcoding](/quest/0.22.x/transcode-broadcast/pure-rust-aac-ac3.md) - software AAC decoding evaluation
