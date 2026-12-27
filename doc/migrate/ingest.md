---
title: From RTMP, SRT, and RTSP ingest to MoQ
description: Replace always-on contribution and camera uploads with MoQ imports
---

# From RTMP, SRT, and RTSP ingest to MoQ

MoQ imports let an existing encoder or camera stay in place while the relay
becomes the shared distribution point. Start with one source, verify the
browser path, then move the rest. The [migration index](/migrate/) links to
WebRTC and HLS bridges for the other side of the pipeline.

## Map the pieces

| Incumbent ingest | MoQ | Migration note |
| --- | --- | --- |
| `nginx-rtmp` or MediaMTX push | `moq import rtmp` | Accept OBS, FFmpeg, or hardware encoder pushes and publish a broadcast. |
| SRT contribution | `moq import srt` | Demux MPEG-TS into tracks, or use passthrough for an untouched multiplex. |
| IP camera wall | `moq import rtsp` | Pull H.264/H.265 and AAC from the camera LAN without re-encoding. |
| Always-on WAN upload | On-demand camera subscriptions | A camera can use `on_demand` so media is pulled only while a track has demand. |
| Regional fan-out | `moq-relay` cluster | A relay fetches one upstream copy and serves local subscribers. |

An incumbent `nginx-rtmp` or MediaMTX deployment commonly looks like this:

```nginx
application live {
    live on;
    on_publish http://127.0.0.1/auth;
    push rtmp://archive.example.com/live;
}
```

## Keep the old push while adding a relay

An RTMP contribution can move first because the encoder still speaks the same
protocol. The relay broadcast is then available to a MoQ player, an HLS
exporter, or an RTMP restream.

```bash
moq --connect https://relay.example.com/ingest --broadcast event.hang \
    import rtmp --listen '[::]:1935'
moq --connect https://relay.example.com/ingest --broadcast event.hang \
    export rtmp --listen '[::]:1936'
```

These CLI listeners are unauthenticated and accept every push on the bound
port. Firewall the port to trusted encoders, or embed `moq-rtmp` to verify a
stream key before accepting a publish. Do not expose it on a public interface
without that policy.

For SRT, choose semantic mode for browser-compatible tracks or pass
`--passthrough` at both ends for a scrambled or multi-program MPEG-TS feed.

```bash
moq --connect https://relay.example.com/ingest --broadcast event.hang \
    import srt --listen '[::]:9000' --passphrase "$SRT_PASSPHRASE"
```

Set an SRT passphrase on every leg. A passphrase protects the transport, while
the relay's auth grant still controls which MoQ path the importer may publish.

## Pull cameras only when a tile is visible

Run the RTSP importer on the camera LAN. It opens an outbound RTSP session, so
the camera does not need an Internet-facing port. The CLI importer is
continuous by default, so `visible="20%"` controls downstream browser demand,
not whether that process pulls the camera. Use the embedded `moq_rtsp::Config`
with `on_demand: true` when the camera itself must stop while no tile watches.

```bash
moq --connect https://relay.example.com/ingest --broadcast cameras/gate.hang \
    import rtsp --connect rtsp://camera-lan/gate
```

```ts
import "@moq/watch/element";

const tile = document.querySelector("moq-watch");
if (!tile) throw new Error("missing camera tile");
tile.setAttribute("url", "https://relay.example.com/ingest");
tile.setAttribute("name", "cameras/gate.hang");
tile.setAttribute("visible", "20%");
tile.setAttribute("muted", "");
```

```html
<moq-watch url="https://relay.example.com/ingest" name="cameras/gate.hang" visible="20%" muted>
  <canvas></canvas>
</moq-watch>
```

The CLI reconnects an RTSP source with a fresh broadcast identity when its RTP
clock restarts. Do not reuse a publisher identity across independent camera
processes.

## Share one connection across stages

`moq` can import, export, and archive through one relay connection. A fatal
stage error ends the command, so split unrelated cameras into separate
processes when they need independent failure domains.

```bash
moq --connect https://relay.example.com/ingest \
    import --broadcast cameras/gate.hang rtsp --connect rtsp://camera-lan/gate \
    -- export --broadcast cameras/gate.hang hls --hls-listen 0.0.0.0:8080 \
    -- export --broadcast cameras/gate.hang archive file:///recordings
```

## Redundant ingest

Run two independent importers on separate hosts or relays under the same
broadcast path. Each process has its own publisher identity, and relays select
one route. A subscriber sees a clean restart when the active publisher fails.
Use [redundant ingest](/setup/redundancy) for the separate-path and
single-publisher multi-route models. An MPEG-TS output that must continue over
a replacement uses `export ts --follow 10s --stitch`.

For an embedded RTSP pull, `moq_rtsp::Client::new` accepts a camera URL and a
`Config` with `on_demand: true`. Its `End::Jumped` result means the RTP clock or
codec changed, so finish the current catalog and start the replacement under a
fresh identity.

```rust
use moq_rtsp::{Client, Config};
use url::Url;

let mut config = Config::default();
config.on_demand = true;
let client = Client::new(Url::parse("rtsp://camera-lan/gate")?, config)?;
let _ = client;
```
