---
title: IP camera dashboards
description: Stream RTSP cameras to a low-latency browser grid with moq import rtsp and moq-rtsp
---

# IP camera dashboards

You can build a live surveillance dashboard for hundreds of RTSP cameras
without uploading every feed. Run [`moq import rtsp`](/bin/rtsp) on
the camera LAN and let the browser pull the feeds it needs through a
[relay](/bin/relay/).

For a staged move from an always-on camera wall, see the [ingest migration
guide](/migrate/ingest).

**On the LAN**, the `moq import rtsp` CLI continuously pulls each camera's
stream so its catalog stays ready (embedding [`moq-rtsp`](https://docs.rs/moq-rtsp)
adds `Config::on_demand` to probe once and release the camera between viewers).
**Across the WAN**, it announces each broadcast but sends no audio or video
to the relay unless someone subscribes to that track. A recorder counts as a
subscriber too.

## Connect a camera

The importer opens both connections outbound. Media travels over the RTSP
connection, so you don't need to expose the camera to the Internet.

```bash
moq --connect https://relay.example.com/anon --broadcast gate.hang \
    import rtsp --connect rtsp://192.168.1.64/stream1
```

This example assumes a test relay with anonymous access under `/anon`.
For private feeds, [restrict who can publish and watch](/bin/relay/auth).

The importer forwards H.264 or H.265 video and AAC audio without re-encoding.
Choose a video codec your browsers can decode with WebCodecs. If the camera
offers only G.711 audio, the importer warns and publishes video alone.

Run the command again with a second camera's URL and the name `yard.hang`.
Separate processes isolate failures. You can [combine imports with
`--`](/bin/cli#multiple-stages) to share one relay connection, but a fatal
error such as a camera refusing access ends the whole command.

After an RTSP disconnect, the CLI retries with backoff. Each RTSP session
starts a fresh broadcast and catalog under the same name because the camera's
RTP clock can restart. The player follows the new broadcast by default.

## Build the browser grid

Install [`@moq/watch`](/lib/js/watch) and import `@moq/watch/element` once
in your app. Give each tile its own canvas.

```html
<style>
    .cameras { display: grid; grid-template-columns: repeat(2, minmax(0, 1fr)); }
    .cameras canvas { display: block; width: 100%; }
</style>

<div class="cameras">
    <moq-watch url="https://relay.example.com/anon" name="gate.hang" muted>
        <canvas></canvas>
    </moq-watch>
    <moq-watch url="https://relay.example.com/anon" name="yard.hang" muted>
        <canvas></canvas>
    </moq-watch>
</div>
```

By default, tiles on the same page share one connection per relay URL.
With `visible="20%"` (the default), a tile downloads video only while the tab
is visible and the canvas is within the viewport or its 20% margin.
`muted` stops audio downloads independently.

To offer both SD thumbnails and an HD close-up, embed
[`moq-rtsp`](https://docs.rs/moq-rtsp) and pull
both camera URLs into one broadcast with a shared catalog (with `Config::on_demand`
if you want idle renditions to release the camera on the LAN too). The player uses
`ResizeObserver` to cap rendition selection by tile size. Shrinking a tile saves
no bandwidth if the camera publishes only one rendition.
