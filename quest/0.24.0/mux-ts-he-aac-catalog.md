# [L] Advertise HE-AAC (SBR/PS) in the TS importer's catalog

## Goal

`moq-mux`'s MPEG-TS importer detects implicit SBR/PS in ADTS AAC streams and advertises the decoded output `sample_rate`, channel layout, and SBR/PS catalog signaling per `hang`'s decoded-output-rate rule, so HE-AAC-capable decoders (browsers/WebCodecs, AudioToolbox, Media Foundation) play broadcast ADTS HE-AAC at full bandwidth and stereo. Non-goals: changing non-TS importers or adding public API.

## Plan

Follow-up from [moq-dev/moq#10837](https://github.com/moq-dev/moq/pull/10837#issuecomment-7468790864). `rs/moq-mux/src/container/ts/import.rs` currently builds the audio catalog solely from the first ADTS header, announcing only the AAC-LC core (24 kHz / mono instead of 48 kHz / stereo) and violating `hang`'s decoded-output-rate rule. Placed in `0.24.0` during 2026-12-06 `/quest-import` triage.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ resize from `[M]` to `[L]`, delete the broken LC-`description` + 48 kHz catalog option, fix the `rs/moq-audio/src/aac.rs` citation, and gate on `/quest-plan` to settle the ISO 14496-3 parser strategy and `symphonia` compatibility choice.

Technical constraints verified in code:
- **Full AAC ICS/Huffman syntax skipping is required:** In ISO 14496-3, `FIL` elements carrying `EXT_SBR_DATA` / PS sit *after* unframed `SCE`/`CPE` elements, which contain Huffman-coded spectral data (`ics_info`, `section_data`, `scale_factor_data`, `tns_data`, `pulse_data`, 11 Huffman spectral codebooks). As `rs/moq-mux/src/codec/aac/mod.rs:451-452` already documents, reaching past channel data requires full Huffman decoding (FFmpeg's `aac_parser.c` only reads ADTS headers; `aacdec.c` reaches `FIL`). Settle whether to build a bounded syntax skipper or reuse a maintained crate on hostile network input.
- **Software-decoder compatibility constraint (only two coherent options):** `moq-audio`'s `symphonia` backend rejects explicit HE-AAC configs in `require_lc_stereo` (`rs/moq-audio/src/aac.rs:21-35`, called at `rs/moq-audio/src/decode/backend/symphonia.rs:43`). Keeping an LC `description` while setting `sample_rate = 48_000` is **not viable** because Windows Media Foundation routes via `aac::needs_platform(&asc.config)` (`rs/moq-audio/src/aac.rs:196-203`), which parses `description`, not catalog fields, so an LC `description` sends Windows back to `symphonia` at half rate. Settle between:
  1. Emit real explicit/backward-compatible SBR/PS in `description` (matching fMP4/CMAF and `MediaFoundation::supports`, accepting that LC-only `symphonia` refuses the rendition), or
  2. Land software HE-AAC decoding (or LC-core fallback) in `moq-audio` first if universal software `moq play` playback of TS HE-AAC broadcasts is required.
- Cover implicit SBR, implicit PS, plain AAC-LC, and malformed/truncated payloads with unit tests and fuzz coverage.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to settle (1) AAC ICS/Huffman syntax-skipping parser vs crate and (2) emitting real SBR/PS `description` (refused by `symphonia`) vs adding software HE-AAC decoding / LC-core fallback in `moq-audio` first (verify: Plan records both settled choices and this wait is deleted).

## Closes

- [#10905](https://github.com/moq-dev/moq/issues/10905)
