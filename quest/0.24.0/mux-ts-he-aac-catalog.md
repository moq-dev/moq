# [M] Advertise HE-AAC (SBR/PS) in the TS importer's catalog

## Goal

`moq-mux`'s MPEG-TS importer detects implicit SBR/PS in ADTS AAC streams and advertises the decoded output `sample_rate`, channel layout, and SBR/PS catalog signaling per `hang`'s decoded-output-rate rule, so HE-AAC-capable decoders (browsers/WebCodecs, AudioToolbox, Media Foundation) play broadcast ADTS HE-AAC at full bandwidth and stereo. Non-goals: changing non-TS importers, adding public API, or implementing software HE-AAC decoding in `symphonia`.

## Plan

Follow-up from [moq-dev/moq#10837](https://github.com/moq-dev/moq/pull/10837#issuecomment-7468790864). `rs/moq-mux/src/container/ts/import.rs` currently builds the audio catalog solely from the first ADTS header, announcing only the AAC-LC core (24 kHz / mono instead of 48 kHz / stereo) and violating `hang`'s decoded-output-rate rule. Placed in `0.24.0` during 2026-12-06 `/quest-import` triage because ISO 14496-3 AAC raw-data-block parsing is non-urgent and carries substantial parser/fuzz surface while current broadcast workarounds remain acceptable.

- Parse AAC raw data blocks (`SCE`/`CPE`/`FIL`) far enough to detect `EXT_SBR_DATA` / PS in fill elements (as FFmpeg's AAC parser does) on bounded, hostile network input.
- **Software-decoder compatibility constraint:** `moq-audio`'s `symphonia` backend (`rs/moq-audio/src/aac.rs:82-87`, `rs/moq-audio/src/decode/backend/symphonia.rs:27-32`) currently rejects explicit HE-AAC configs (`mp4a.40.5`/`29` and backward-compatible sync extensions alike) and only plays implicit-SBR streams as the AAC-LC core. Decide when implementing whether to:
  - advertise explicit SBR/PS in `description` and document that LC-only decoders (`symphonia`) refuse the rendition (matching how `symphonia` already refuses explicit HE-AAC from fMP4/CMAF), or
  - keep an LC-compatible `description` while correcting `sample_rate` and `channel_count`, or land an HE-AAC-capable software decoder (or LC-core fallback) first if universal software `moq play` playback of TS-only HE-AAC broadcasts is required.
- Cover implicit SBR, implicit PS, plain AAC-LC, and malformed/truncated payloads with unit tests and fuzz coverage.

Public API: none. Wire: none.

## Waiting

- Maintainer (action): run a dedicated `/quest-plan` session to settle the HE-AAC catalog signaling vs `symphonia` software-decoder compatibility choice (explicit SBR/PS in `description`, LC-compatible `description`, or software HE-AAC decoder first) before implementation starts (verify: chosen option is recorded in Plan and this wait is deleted).

## Closes

- [#10905](https://github.com/moq-dev/moq/issues/10905)
