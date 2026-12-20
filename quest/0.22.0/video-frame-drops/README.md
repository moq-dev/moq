# moq-video can rule out frame drops on every backend

## Goal

A `moq-video` caller that needs one access unit per submitted frame
(frame-exact analysis, latency measurement that matches frames by timestamp,
a player sampling the newest frame on a fixed tick) gets it whichever
backend `Auto` picks: no rate-control skip and no throughput drop inside an
encoder. Today whether a frame can vanish depends on the backend: OpenH264
and VideoToolbox drop to hold the cap, MediaCodec may drop under a vendor
CBR and also drops a frame when no input buffer frees within 10 ms, and
V4L2 and Media Foundation leave it to the driver.

Non-goals: holding a hard real-time bitrate cap while drops are ruled out;
exposing the setting in moq-ffi, libmoq, moq-cli, or moq-transcode yet;
an `Encoder::dropped()` counter.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10105](https://github.com/moq-dev/moq/issues/10105), a follow-up to the
closed [moq-dev/moq#9504](https://github.com/moq-dev/moq/pull/9504)): ✅ a
backend-agnostic frame-drop setting plus a separate MediaCodec
input-buffer fix, each in its own PR (rejected: only the MediaCodec fix;
dropping both).

The remaining MediaCodec input-buffer fix belongs in `0.22.0`. It prevents
a shipped encoder from silently dropping a frame it accepted.

This README has no work of its own: the epic completes when its children
land.

## Closes

- [#10105](https://github.com/moq-dev/moq/issues/10105)
