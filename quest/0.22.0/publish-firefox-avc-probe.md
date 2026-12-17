# [S] Reject lookahead-buffering encoders in Firefox realtime publishing probe

## Goal

Default `@moq/publish` video codec selection in Firefox avoids lookahead-buffering software AVC encoders so live video starts with low latency and A/V sync, verified through the production codec-selection path while keeping explicit codec requests honest.

## Plan

Imported 2026-12-15 (maintainer pick). [moq-dev/moq#11835](https://github.com/moq-dev/moq/pull/11835) (`87b8585b68`) measured Firefox 157 on Linux arm64 with realtime WebCodecs at 320×240: software AVC Baseline (`avc1.42E01E`) held 42 input frames before emitting its first chunk (leaving audio 2.3 s ahead of video), whereas VP9 and VP8 emitted after one frame. `#11835` landed Firefox capture QA with a temporary `fixtureCodec` VP9 workaround in `test/interop/clients/js/src/capabilities.ts` and `test/interop/clients/js/src/fixture.ts`.

- Extend `probeEncoder` in `js/publish/src/video/probe.ts` to yield/await encoder dequeue/output turns across encoded probe frames (rather than calling `encode()` in one synchronous loop immediately followed by `flush()`) and refuse encoders that still emit zero chunks before `flush()`, distinguishing multi-GOP lookahead buffering from legitimate async hardware encoders in Chromium and Safari without relying on flaky wall-clock waits.
- Keep explicit codec requests (`Config.codec` in `js/publish/src/video/encoder.ts`) honest: do not silently switch away from a caller-requested codec when rejecting lookahead-buffering candidates during default codec selection.
- Add unit tests in `js/publish/src/video/` with both a lookahead-buffering mock encoder (emits only on `flush()`) and a low-delay async mock encoder (emits before `flush()`), plus explicit codec selection coverage.
- Verify default Firefox codec selection passes A/V sync and late-join checks in the media harness (`just test media --media-publisher firefox`).
- Remove `#11835`'s `fixtureCodec` VP9 workaround in `test/interop/clients/js/src/capabilities.ts` and `test/interop/clients/js/src/fixture.ts` so Firefox exercises the production default codec-selection path, adapting the codec-transition target in `fixture.ts` if Firefox defaults to VP8 so the codec-rename and VP8 resize checks stay active.

Public API: none (behavior improvement in default video codec selection). Wire: none.

## Closes

- [#12011](https://github.com/moq-dev/moq/issues/12011)
