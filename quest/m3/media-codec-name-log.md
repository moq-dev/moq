# [XS] Android logs name the MediaCodec that opened

## Goal

Opening an Android video encoder or decoder logs the MediaCodec name on API 28+, so a silent
software fallback shows up in logs (VideoToolbox already logs whether it chose hardware).

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

From [moq-dev/moq#9908](https://github.com/moq-dev/moq/pull/9908). `AMediaCodec_getName` needs
API 28, above the crate's API 26, so load it at runtime and skip the name below 28. One `info` line
per opened codec.

The `ndk` crate keeps `MediaCodec`'s `AMediaCodec*` private (`as_ptr`) and its `name()` links
`AMediaCodec_getName` at build time, so neither reaches the runtime-loaded symbol. Candidate
approaches are in [#10529](https://github.com/moq-dev/moq/pull/10529) `## Waiting`.
