# [S] Decode the published rendition for @moq/publish encoded preview

## Goal

`@moq/publish`'s encoded preview (`js/publish/src/preview.ts`) taps and decodes the published rendition's actual `EncodedVideoChunk` output (deleting the duplicate VBR `VideoEncoder` in `preview-transcode.ts`), falling back to raw capture preview while `onDemand` has zero subscribers so idle preview incurs no extra encode cost.

Non-goals: changing public `@moq/publish` APIs (`Transcode` is internal).

## Plan

Tracked in [moq-dev/moq#10236](https://github.com/moq-dev/moq/issues/10236).

Decided 2026-12-02 (maintainer, `/quest-import` of `#10236`): ✅ when `onDemand` has zero remote subscribers and the rendition's `VideoEncoder` is idle, fall back to raw capture preview instead of running an encoder solely for local preview (rejected: keeping the rendition encoder active as local demand; running a separate preview encoder when idle).

Steps:
- Tap `EncodedVideoChunk`s emitted by the rendition's `VideoEncoder` (`js/publish/src/video/encoder.ts`) into a lightweight preview decoder when encoded preview is active and the rendition is encoding.
- When `onDemand` has 0 subscribers (rendition encoder idle), fall back to rendering raw capture frames directly, and delete `js/publish/src/preview-transcode.ts`'s duplicate VBR `VideoEncoder`.
- Add unit tests covering active-rendition preview decoding (including quantizer mode) and raw-capture fallback while idle.

Public API: none. Wire: none.

## Closes

- [#10236](https://github.com/moq-dev/moq/issues/10236)
