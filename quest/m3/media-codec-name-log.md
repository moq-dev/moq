# [XS] Logs name the codec that opened

## Goal

Opening a video encoder or decoder logs which implementation it got: the MediaCodec name on
API 28+, and whether VideoToolbox chose hardware, so a silent software fallback shows up in
logs.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

From [moq-dev/moq#9908](https://github.com/moq-dev/moq/pull/9908). MediaCodec's
`AMediaCodec_getName` needs API 28, above the crate's API 26, so load it at runtime and skip the
name below 28. VideoToolbox reports hardware use through the session's
`UsingHardwareAcceleratedVideoEncoder`/`Decoder` property. One `info` line per opened codec.
