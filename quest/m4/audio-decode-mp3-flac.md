# [S] Software MP3 and FLAC decode

## Goal

`moq-audio` decodes MP3 and FLAC on every platform, in software, so the
`mp3` and `flac` renditions moq-mux imports (FLV, MKV, CMAF) play in `moq play`
and the OBS source.

## Plan

Two software candidates behind the decode seam
(`rs/moq-audio/src/decode/backend`), from symphonia's pure-Rust MP3 and FLAC
decoders beside the AAC one already there. Each packet readies one output at
once, so neither needs the consumer's held-output placement.

- MP3 reports its 529-sample decoder delay through `Backend::delay` only if the
  conformance reference says so; FFmpeg's native decoder keeps it when no
  gapless header names it, which is every FLV and TS stream.
- FLAC takes its STREAMINFO from the catalog description.
- Fixtures and reference comparison as in
  `rs/moq-audio/src/decode/test_data/README.md`: MP3 in FLV (TS stream type 0x03
  imports as MP2) and FLAC in CMAF.

Found by the Media Foundation decode quest (moq-dev/moq#10170): the inbox MP3
decoder MFT merges the first two packets' output and drops the decoder delay,
breaking one output per packet, and the inbox FLAC decoder MFT blocks in
`ProcessOutput` on its second packet, so Media Foundation advertises neither.

## Waiting

- Maintainer: decode MP3 and FLAC in software on every platform, rather than through Windows' Media Foundation decoders, which the Media Foundation quest found unusable for them?
  - Software everywhere (Recommended) - one decoder per codec on every host, one output per packet, no platform quirks
  - Media Foundation MP3 on Windows only - re-chunk its merged output by MP3 frame length and align its trimmed delay; FLAC stays undecoded
  - Drop MP3 and FLAC decode - leave both renditions unplayable
