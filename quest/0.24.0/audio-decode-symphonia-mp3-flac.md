# [S] Software MP3 and FLAC decode in moq-audio with symphonia

## Goal

`moq-audio` decodes MP3 and FLAC in software on every platform through `symphonia` behind the decode backend seam (with conformance fixtures), so `mp3` and `flac` renditions imported by `moq-mux` (FLV, MKV, CMAF) play in `moq play` and the OBS source. Non-goals: Media Foundation MP3/FLAC MFT support or new public API.

## Plan

Found by Windows Media Foundation decode work ([moq-dev/moq#10170](https://github.com/moq-dev/moq/pull/10170)): the inbox MP3 decoder MFT merges the first two packets and drops decoder delay, and the inbox FLAC decoder MFT blocks on its second packet.

Decided (maintainer, [moq-dev/moq#10170](https://github.com/moq-dev/moq/pull/10170#issuecomment-7334024229)): ✅ use `symphonia`'s pure-Rust MP3 and FLAC decoders on every platform beside the existing AAC backend (rejected: Media Foundation MP3 on Windows only; dropping MP3 and FLAC decode).

- Add software MP3 and FLAC candidates under `rs/moq-audio/src/decode/backend` using `symphonia`; each packet readies one output immediately, so neither needs held-output placement.
- Report MP3's 529-sample decoder delay through `Backend::delay` only if the conformance reference says so (FFmpeg keeps it when no gapless header names it, which is every FLV and TS stream).
- Read FLAC `STREAMINFO` from the catalog description.
- Add conformance fixtures and reference comparisons per `rs/moq-audio/src/decode/test_data/README.md`: MP3 in FLV (not TS, where stream type `0x03` selects MP2) and FLAC in CMAF.

Public API: none. Wire: none.

## Closes

- [#10922](https://github.com/moq-dev/moq/issues/10922)
