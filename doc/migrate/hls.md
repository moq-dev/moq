---
title: From HLS and LL-HLS to MoQ
description: Keep HLS players while moving a live packager and DVR to MoQ
---

# From HLS and LL-HLS to MoQ

MoQ can sit next to an FFmpeg or RTMP packager while browsers move to a live
subscription. Keep the existing HLS URL during the migration, and publish one
broadcast that both a MoQ player and the HLS exporter can read. The
[migration index](/migrate/) links the other incumbent paths.

## Map the pieces

| HLS stack | MoQ | Migration note |
| --- | --- | --- |
| FFmpeg or RTMP into a packager | `moq import rtmp` or `moq import ts` | The importer preserves timestamps and publishes tracks to a relay. |
| Packager origin and CDN | `moq-relay` | Relays cache groups and deduplicate matching upstream subscriptions. |
| `hls.js` with `lowLatencyMode` | `<moq-watch delay="300ms">` | Viewers choose a delay independently instead of sharing a playlist edge. |
| DVR playlist | `moq export archive` and `mode="dvr"` | Keep a live tail in the relay and record older media to an archive. |

## Replace the player first

An HLS player normally owns the playlist reload loop:

```ts
type HlsPlayer = { loadSource(url: string): void; attachMedia(video: HTMLVideoElement): void };
declare const hls: HlsPlayer;
declare const video: HTMLVideoElement;
hls.loadSource("https://cdn.example.com/live/event.m3u8");
hls.attachMedia(video);
```

The MoQ player subscribes to the same event broadcast. `<moq-watch-support>`
can show a progressive fallback when a browser lacks a required decoder.

```html
<moq-watch delay="300ms">
  <canvas></canvas>
</moq-watch>
```

```ts
import "@moq/watch/element";
import "@moq/watch/support/element";
import { isSupported } from "@moq/watch/support";
import type MoqWatch from "@moq/watch/element";

declare function mountHls(url: string): void;
const watch = document.querySelector("moq-watch") as MoqWatch | null;
if (!watch) throw new Error("missing moq-watch");
const support = await isSupported();
const video = support.video.decoding;
const moqReady =
	support.audio.decoding.aac !== "none" &&
	support.audio.render &&
	support.video.render &&
	video !== undefined &&
	(video.h264.software || video.h264.hardware);
if (!moqReady) {
	mountHls("https://hls.example.com/event.hang/master.m3u8");
} else {
	watch.setAttribute("url", "https://relay.example.com/anon");
	watch.setAttribute("name", "event.hang");
	watch.setAttribute("delay", "300ms");
}
```

Leave the old HLS player on the packager URL until the new player has been
measured on the devices you support. A `mode="dvr"` watch can seek the live
retention window, and an `archive` attribute extends that range.
When support detection rejects the MoQ player, keep the same broadcast on
`moq export hls --low-latency --cors-origin https://app.example.com` behind a
TLS proxy at `https://hls.example.com` and let
`hls.js` handle the fallback URL. `isSupported()` from `@moq/watch/support`
returns the report used by the support element, so the application can choose
the player before opening either one.

## Run both outputs during the cutover

Import the existing contribution once, then serve both protocols from the same
broadcast. The HLS listener is classic HLS by default. Add `--low-latency` for
parts and blocking reloads.

```bash
moq --connect https://relay.example.com/anon --broadcast event.hang \
    import rtmp --listen '[::]:1935'
moq --connect https://relay.example.com/anon --broadcast event.hang \
    export hls --hls-listen '[::]:8089' --low-latency --cors-origin https://app.example.com
```

The RTMP listener is unauthenticated. Firewall it to trusted encoders or put
an authenticated `moq-rtmp` embedder in front of it.

For an archive, write the broadcast to object storage and replay it under a
new name before exporting it again.

```bash
moq --connect https://relay.example.com/anon --broadcast event.hang \
    export archive s3://recordings
moq --connect https://relay.example.com/anon --broadcast event-replay.hang \
    import archive s3://recordings/event.hang/@TOKEN
moq --connect https://relay.example.com/anon --broadcast event-replay.hang \
    export hls --hls-listen '[::]:8090' --cors-origin https://app.example.com
```

Open the replay master with `?start=0` to list the whole recording. A live
playlist is only `--window` long by default, so raise both `--window` and the
importer's `--max-age` when live DVR needs a longer rewind range.

## Encoder and delivery checklist

- Keep every GOP inside the catalog's declared `sync.interval`. FFmpeg
  pipelines commonly use `-bf 0` for a predictable low-latency path.
- Do not put a generic L7 proxy in front of the relay's WebTransport endpoint.
  Follow the [hosting guidance](/setup/hosting) for UDP and TCP passthrough.
  An L7 proxy in front of the HLS listener is fine only when it preserves
  blocking reloads and keys cached playlists by the complete query string. The
  query carries each client's `_HLS_*` directives.
- LL-HLS still needs HTTP/2 and a player that supports parts. MoQ's browser
  player needs WebCodecs support and does not supply commercial DRM.
- HLS DRM such as FairPlay remains on the HLS path. Do not promise that a MoQ
  player can consume an existing encrypted HLS presentation.
- For a Rust embedder, `moq_hls::server::Config { low_latency: true, .. }`
  enables the same low-latency server behavior.

The equivalent Rust setting is a typed configuration value that can be mounted
behind the application's own HTTP router:

```rust
use moq_hls::server::Config;

let mut config = Config::default();
config.low_latency = true;
assert!(config.low_latency);
```
