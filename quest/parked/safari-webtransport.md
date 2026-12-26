# [S] Safari WebTransport returns when WebKit refills its windows

## Goal

Once a shipping Safari refills QUIC `MAX_DATA` and `MAX_STREAMS_UNI` credit, `@moq/net` stops routing WebKit browsers to the WebSocket and qmux fallback: `isWebTransportUserAgentSupported` admits the fixed Safari and iOS/iPadOS versions and later, and a Safari watcher plays indefinitely over WebTransport as Chrome does. The media harness also publishes from Safari, covering the worker capture path no Linux Playwright engine takes.

Non-goals: implementing a client-side session rotation workaround to dodge WebKit's stream limit, or patching WebKit directly from this repository.

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#2388](https://github.com/moq-dev/moq/issues/2388)): ✅ restore one parked quest tracking Safari's ~7,000 incoming unidirectional stream / ~16 MiB freeze without restoring a separate WebKit-patch quest (rejected: planning `[L]` session rotation or closing `#2388`).

Verified state on `main`:
- `js/net/src/connection/browser.ts:8-17`: `isWebTransportUserAgentSupported` refuses WebKit and iOS unconditionally (citing [WebKit bug 319818](https://bugs.webkit.org/show_bug.cgi?id=319818)) and parses no Safari or iOS version.
- Root cause confirmed in [moq-dev/moq#2388](https://github.com/moq-dev/moq/issues/2388): Apple's `Network.framework` QUIC layer (used by `NetworkTransportSessionCocoa.mm`) never raises `MAX_DATA` past 16 MiB or `MAX_STREAMS_UNI` past ~7,400–7,600 even when streams are read to FIN and closed (Apple Feedback `FB25612910`, `FB25613538`, attached to [WebKit bug 319818](https://bugs.webkit.org/show_bug.cgi?id=319818)).

Implementation guidance once fixed Safari ships:
- Name the exact Safari and iOS/iPadOS releases shipping the fix in the `js/net/src/connection/browser.ts` comment, parse the Safari/iOS version in `isWebTransportUserAgentSupported`, and replace the unconditional WebKit/iOS refusal with a version gate keeping older releases on the WebSocket/qmux fallback.
- Before flipping the gate, rerun the raw WebTransport reproduction from [moq-dev/moq#2388](https://github.com/moq-dev/moq/issues/2388) (~7,600 eleven-byte unidirectional streams and ~16 MiB of data) on the fixed Safari, then run a watch longer than two minutes in the QA harness on Safari for macOS and on Chrome, Firefox, and Edge for iOS, with desktop Chrome and Firefox as controls.
- Cover the worker capture path in `js/publish/src/video/processor.ts` from a Safari publisher in the media harness (frame transfer, source replacement, cancellation with a read pending, and closing every `VideoFrame`).
- Check whether Safari's `WebTransport.getStats()` populates `estimatedSendRate` (Safari 26.4 reported `null`, holding the publisher's `Reservation.rate` until populated) and record the result.
- Update `doc/lib/js/index.md`.

Public API: none (behavior change in `isWebTransportUserAgentSupported`). Wire: none.

## Waiting

- WebKit: [WebKit bug 319818](https://bugs.webkit.org/show_bug.cgi?id=319818) (Apple Feedback `FB25612910` / `FB25613538`) ships in a Safari and iOS/iPadOS release that refills QUIC `MAX_DATA` and `MAX_STREAMS_UNI` windows; check the bug tracker and rerun the ~7,600-stream / ~16 MiB reproduction on that release.

## Closes

- [#2388](https://github.com/moq-dev/moq/issues/2388)
