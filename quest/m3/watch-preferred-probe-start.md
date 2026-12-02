# [M] Start @moq/watch playback as soon as the preferred rendition passes its codec probe

## Goal

`@moq/watch` probes the preferred video (and audio) rendition first, publishes availability progressively so playback starts immediately once the preferred rendition passes without blocking on slow or hanging probes for other renditions, and passes the accepted codec string into `Video.Decoder` to eliminate the duplicate `VideoDecoder.isConfigSupported` call.

Non-goals: breaking public `@moq/watch` APIs or changing catalog schemas.

## Plan

Tracked in [moq-dev/moq#10196](https://github.com/moq-dev/moq/issues/10196).

Today `SupportProbe.run()` (`js/watch/src/support-probe.ts`, shared by `js/watch/src/video/source.ts` and `js/watch/src/audio/source.ts`) awaits every rendition sequentially before calling `publish()` once at the end (so a single hanging non-preferred decoder probe stalls playback forever), and `Video.Decoder.#accept()` (`js/watch/src/video/decoder.ts`) runs `VideoDecoder.isConfigSupported` a second time for the chosen rendition.

Steps:
- Probe the preferred rendition first in `SupportProbe.run()`, publishing `out.available` progressively as bounded-concurrency probes for remaining renditions settle, and emitting `NotSupportedError` only once all probes settle with no supported rendition.
- Verify ABR `#runSelected` / `#runCeiling` in `video/source.ts` and `audio/source.ts` handles incremental rendition arrivals without thrashing or restarting cleanly-playing video.
- Pass the accepted codec spelling from `SupportProbe` into `Video.Decoder` so `#accept()` does not re-probe the same config.
- Add unit tests covering a hanging non-preferred probe (playback starts on the preferred rendition), all-unsupported error emission, and single `isConfigSupported` invocation per chosen rendition.

Public API: none. Wire: none.

## Closes

- [#10196](https://github.com/moq-dev/moq/issues/10196)
