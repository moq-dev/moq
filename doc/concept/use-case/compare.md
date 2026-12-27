---
title: MoQ, WebRTC, or LL-HLS?
description: Compare live streaming latency, fan-out costs, ingest, Safari and device support, standards, and DRM.
---

# MoQ, WebRTC, or LL-HLS?

If you already run one of these stacks, use the [migration guides](/migrate/)
for an incremental cutover that keeps incumbent clients online.

- **MoQ** lets speakers and viewers share a live broadcast while each
  chooses how much to buffer.
- **WebRTC** fits a call where you want the browser to handle capture,
  encoding, and playback.
- **Low-Latency HLS (LL-HLS)** fits a broadcast where viewers can wait a
  few seconds and you want to use an HTTP CDN and existing HLS players.

## Latency and fan-out

| Protocol | What sets the delay? | What grows with the audience? |
| --- | --- | --- |
| MoQ | Relays forward frames as they arrive. A viewer can show video immediately on decode (without audio) or buffer seconds of media to absorb jitter. | A MoQ relay merges matching subscriptions upstream and caches recent media. It still sends a copy to each viewer. |
| WebRTC | Typically a fraction of a second on a good path. The codec, network route, and receiver's jitter buffer set the delay. | The sender uploads a copy per peer, or a selective forwarding unit (SFU) takes on that bandwidth and per-viewer session cost. TURN adds relay traffic when peers can't connect directly. |
| LL-HLS | Usually a few seconds. [Apple targets two seconds or less](https://developer.apple.com/videos/play/wwdc2020/10228/). The player stays several partial segments behind live. | CDN edges cache parts and segments. Shorter parts mean more HTTP requests, and the CDN must support blocking playlist reloads. |

For MoQ, the [player's delay](/lib/js/watch#attributes) is only part of
the time from camera to screen. To measure encoding through presentation
on one machine, run `nix develop --command just bench-browser --scenarios media`
in the [repository](https://github.com/moq-dev/moq/tree/main/bench/browser).
The test matches frames painted in one Chromium tab to frames displayed in
another over WebTransport. Measure your own network and devices before
setting a latency target.

## Playback and DRM

**MoQ** needs a player. [`@moq/net`](/lib/js/#browser-support) prefers WebTransport
in Chrome, Edge, and recent Firefox. On Safari and iOS it uses
[WebSocket](/concept/transport#websocket-fallback)
because WebKit can stall long WebTransport sessions. A lost TCP packet can
then delay every track on the socket.

[`@moq/watch`](/lib/js/watch) requires a WebCodecs
[`VideoDecoder`](https://developer.mozilla.org/en-US/docs/Web/API/VideoDecoder#browser_compatibility)
for the video's codec. Safari and iOS gained that API in 16.4. On versions
16.4 through 17.3, supply JavaScript polyfills for
[`Promise.withResolvers`](https://developer.mozilla.org/en-US/docs/Web/JavaScript/Reference/Global_Objects/Promise/withResolvers#browser_compatibility)
and [`AbortSignal.any`](https://developer.mozilla.org/en-US/docs/Web/API/AbortSignal/any_static#browser_compatibility).
If `AudioDecoder` is missing, the player loads `@moq/libav` for Opus and AAC.

Without `VideoDecoder`, serve [classic HLS](/bin/hls) with `moq export hls`,
or build a native app with the [Swift SDK](/lib/swift/) on iOS 16+.
The exporter needs a declared join interval and player-compatible codecs.
It serves classic HLS playlists, or low-latency ones with `--low-latency`.

**WebRTC** ships in major desktop and mobile browsers, including Safari.
On smart TVs and consoles, check the specific model for WebRTC or the APIs
your MoQ player needs. WebRTC and MoQ over QUIC or secure WebSocket encrypt
media in transit. Neither WebRTC nor this project's MoQ player provides
commercial DRM.

**LL-HLS** plays natively on recent Apple devices and through players such
as [hls.js](https://github.com/video-dev/hls.js) in browsers with Media Source
Extensions. For protected content, HLS supports DRM such as
[FairPlay](https://developer.apple.com/streaming/fps/) on Apple devices.
Verify DRM and low-latency support separately on each TV or console.
A player that only understands classic HLS can play the full segments
further behind live.

## Ingest and standards

- **MoQ** accepts [browser](/lib/js/publish) and [OBS](/bin/obs) publishers
  directly. [Gateways](/bin/#gateways) accept RTMP, SRT, and WHIP.
  You can [deploy `moq-relay`](/setup/prod) or use a MoQ CDN. Check draft
  and media format compatibility before mixing implementations. This project
  uses moq-lite and hang and supports a subset of the [IETF MoQ drafts](/concept/standard).
- **WebRTC** has a [W3C browser API](https://www.w3.org/TR/webrtc/) and
  [IETF protocols](https://www.rfc-editor.org/rfc/rfc8825). Publish from a
  browser using your application's signaling or from an encoder using
  [WHIP](https://www.rfc-editor.org/rfc/rfc9725).
- **LL-HLS** is [Apple's extension to HLS](https://developer.apple.com/documentation/http-live-streaming/enabling-low-latency-http-live-streaming-hls).
  Feed an encoder or packager, often over RTMP or SRT, to produce the
  playlists, parts, and segments the CDN serves.

See [distribution](/concept/use-case/distribution) for how MoQ handles
congestion and [conferencing](/concept/use-case/conferencing) for how
participants publish and subscribe on the same session.
