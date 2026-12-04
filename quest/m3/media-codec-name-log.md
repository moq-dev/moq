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
`AMediaCodec_getName` at build time, so neither reaches the runtime-loaded symbol.

Decided 2026-12-03 (maintainer, [#10529](https://github.com/moq-dev/moq/pull/10529)): the VideoToolbox
half landed; this quest stays open for Android. ✅ ask upstream first
([rust-mobile/ndk#522](https://github.com/rust-mobile/ndk/issues/522): expose the `AMediaCodec*` or a
runtime-checked `name`), then bump `ndk` and load `getName` at runtime (rejected for now: probing by
name with an extra codec instantiation per open; deleting the Android half).

## Waiting

- rust-mobile/ndk: expose `MediaCodec`'s `AMediaCodec*` or a runtime-checked `name` in a release ([rust-mobile/ndk#522](https://github.com/rust-mobile/ndk/issues/522)); check the issue and crates.io for a release past 0.9.
