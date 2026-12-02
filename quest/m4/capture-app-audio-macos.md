# [S] Per-app audio on macOS

## Goal

`moq_audio::capture` captures one application's audio on macOS, so a creator
can stream a game without their music. The Linux and Windows halves live in
their capture parity quests.

## Plan

Decided 2026-10-26 (maintainer). ScreenCaptureKit already delivers system
audio here (`Source::System`), and an `SCContentFilter` that includes only one
application's windows limits the audio to that app. Apps are listed from
`SCShareableContent`, so only a running app can be chosen. It needs the
Screen Recording permission, like system audio. Per-app audio is its own
source variant naming the application: `Source::App`, listed by
`capture::apps`, which Windows already captures and macOS reports as
`Unsupported`. Its id is the app identity moq-video's listing uses, one that
survives a restart (decided 2026-12-01 on
[moq-dev/moq#10169](https://github.com/moq-dev/moq/pull/10169)).
`Source::System` keeps capturing all desktop audio through its display filter.

## Related

- [Linux capture parity](/quest/m3/capture-linux.md) - per-app audio through PipeWire nodes
