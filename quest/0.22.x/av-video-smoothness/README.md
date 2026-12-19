# A/V video smoothness

## Goal

Prevent video frame-burst dumps and jitter-buffer starvation when audio is
enabled alongside video in `@moq/watch` (and shared `Sync` inter-track offset
handling in `moq-mux`).

Complements the browser live decode-ahead cap and `test/audio-quality` video
cadence metrics (`video_cadence_ms`, `video_bursts`, `video_late`, `av-wifi`)
in https://github.com/moq-dev/moq/pull/12623.

Non-goals:
- Breaking public APIs or wire formats (additive `0.22.x` only).
- Native Rust video-only presentation easing (deferred by
  [sync-clock.md](/quest/0.22.0/audio-playout-fixes/sync-clock.md) until
  [safari-bt-native-av.md](/quest/0.22.x/audio-playout-quality/safari-bt-native-av.md)
  measurements confirm a need).
- Native `moq-video` `Sync` binding (owned by
  [watch-crate.md](/quest/0.22.x/media-transport-bench/watch-crate.md)).
- Deprioritizing NetEQ's 2 s audio observation tail below video without
  evidence it delays video (doing so risks starving NetEQ under congestion).

## Plan

Staged into two follow-up quests after the `0.22.0` shared-clock fixes land:

1. [Ease presentation delay decreases in browser Sync](/quest/0.22.x/av-video-smoothness/sync-delay-fall-easing.md)
2. [Compensate steady-state inter-track arrival offset in Sync](/quest/0.22.x/av-video-smoothness/sync-inter-track-offset.md)

Public API: none. Wire: none.
