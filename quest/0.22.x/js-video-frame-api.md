# [M] Public owned VideoFrame stream and latest-frame helper across @moq/watch and @moq/publish

## Goal

Custom WebGL/WebGPU renderers compositing multiple video tiles (such as `hang.live`) can consume decoded and captured `VideoFrame`s through a documented, worker-safe public API with explicit frame ownership on `@moq/watch` and `@moq/publish`, without reading `@internal` decoder fields or duplicating a latest-frame pump.

## Plan

Decided 2026-12-13 (maintainer, `/quest-import` of [moq-dev/moq#11491](https://github.com/moq-dev/moq/issues/11491)):
- ✅ Add an owned, transferable `VideoFrame` subscription stream on `@moq/watch` plus a shared latest-frame holder helper, rather than exposing the borrowed `@internal` `decoder.out.frame` signal, so custom multi-tile renderers work both now and across a future off-thread watch worker (rejected: making borrowed `decoder.out.frame` public; closing and waiting for `watch-worker`).
- ✅ Share `Fanout<VideoFrame>` and a `latestFrame(effect, stream)` helper via `@moq/video` (re-exported by `@moq/watch` and `@moq/publish`), and expose `Watch.Video.Decoder.frames` as a `Fanout<VideoFrame>` mirroring `Publish.Video.Capture.out.frames` (rejected: adding an ad-hoc `decoder.subscribe()` method without sharing `Fanout` across packages).

Implementation guidance:

- Move `Fanout` (from `js/publish/src/fanout.ts`) into `@moq/video` alongside a `latestFrame(effect, frames)` helper (accepting either a `Fanout<VideoFrame>` or a `Getter<Fanout<VideoFrame> | undefined>`, subscribing with `queue = 1`, holding one owned `VideoFrame`, closing superseded frames and the held frame on teardown, and returning a `Getter<VideoFrame | undefined>`). Re-export both from `@moq/video`, `@moq/publish`, and `@moq/watch` so existing `@moq/publish` imports stay backwards-compatible (`phase = "additive"`).
- Expose `readonly frames: Fanout<VideoFrame>` on `Watch.Video.Decoder` (`js/watch/src/video/decoder.ts`), backed by a decoder-owned stream that lives for the lifetime of the decoder across rendition switches (rather than ending on a track swap), cloning each paced frame for active subscribers (zero extra clones when no subscriber is attached) and closing on `Decoder.close()`, while keeping `out.frame` `@internal` for the built-in renderer and future worker boundary.
- Document ownership and lifecycle guarantees (every frame from `Fanout.subscribe(effect)` is owned by the reader and must be closed; `latestFrame()` owns and closes frames automatically while `effect` lives; the `ReadableStream<VideoFrame>` returned by `subscribe()` is what can be transferred across a worker boundary).
- Add unit tests for `Watch.Video.Decoder.frames` (zero-subscriber overhead, multi-subscriber clone isolation, survival across rendition switches, close cleanup) and `latestFrame()` (superseding closes old frames, abort/close cleans up, no leaked frames), plus `.d.ts` consumer verification (`stripInternal`).
- Unblocks `moq-dev/hang.live`'s `quest/m2/adopt-moq-frame-api.md` once published/bumped.

## Closes

- [#11491](https://github.com/moq-dev/moq/issues/11491)

## Related

- [js/watch: playback runs in a worker, drawing to an OffscreenCanvas](/quest/m4/watch-worker.md) - the owned `ReadableStream<VideoFrame>` returned by `subscribe()` stays transferable when decoding moves off the main thread
