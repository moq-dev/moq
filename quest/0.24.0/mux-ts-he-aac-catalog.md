# [M] Advertise HE-AAC (SBR/PS) in the TS importer's catalog

## Goal

`moq-mux`'s MPEG-TS importer detects implicit SBR/PS in ADTS AAC streams and advertises the decoded output `sample_rate`, channel layout, and explicit SBR/PS `AudioSpecificConfig` in the hang catalog, so every decoder plays broadcast ADTS HE-AAC at full bandwidth and stereo. Non-goals: changing non-TS importers or adding public API.

## Plan

Follow-up from [moq-dev/moq#10837](https://github.com/moq-dev/moq/pull/10837#issuecomment-7468790864). `rs/moq-mux/src/container/ts/import.rs` currently builds the audio catalog solely from the first ADTS header, announcing only the AAC-LC core (24 kHz / mono instead of 48 kHz / stereo) and violating `hang`'s decoded-output-rate rule.

- Parse AAC raw data blocks (`SCE`/`CPE`/`FIL`) far enough to detect `EXT_SBR_DATA` / PS in fill elements (as FFmpeg's AAC parser does) on bounded, hostile network input.
- Advertise the doubled output `sample_rate`, PS channel layout, and an explicitly signaled `AudioSpecificConfig` (audioObjectType 5 or 29, or backward-compatible sync-extension form) in the catalog.
- Cover implicit SBR, implicit PS, plain AAC-LC, and malformed/truncated payloads with unit tests and fuzz coverage.

Public API: none. Wire: none.

## Closes

- [#10905](https://github.com/moq-dev/moq/issues/10905)
