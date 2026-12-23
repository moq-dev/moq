---
title: Python
description: Async MoQ client, server, media, and codec bindings via moq-rs
---

# Python

[![PyPI](https://img.shields.io/pypi/v/moq-rs)](https://pypi.org/project/moq-rs/)

`moq-rs` on PyPI (imported as `moq`): idiomatic `asyncio` wrapper around `moq-ffi` with async context managers and async iterators. Python 3.11+ with prebuilt wheels for Linux (x86_64, aarch64), macOS (arm64), and Windows (x64).

```bash
pip install moq-rs      # or: uv add moq-rs
```

## Subscribe

```python
import asyncio, moq

async def main():
    async with moq.Client("https://cdn.moq.dev/anon") as client:
        # Lists `live` and every path beneath it; prefixes stay origin-relative.
        async for event in client.announced("live"):
            # A path stays present across publisher restarts: hold client.follow(path) to
            # be handed each new run, or None once it goes offline.
            if not isinstance(event, moq.AnnounceEventPresent):
                continue  # AnnounceEventAbsent
            announcement = event.announce
            print(announcement.prefix)
            broadcast = await client.request(announcement.prefix)
            catalog = await moq.media.catalog(broadcast)
            id, audio = next(iter(catalog.audio.items()))
            async for frame in await moq.media.TrackConsumer.subscribe(broadcast, id, audio):
                if isinstance(frame, moq.media.MediaFrame):
                    print(frame.timestamp, len(frame.payload))
                else:
                    print("media break", frame)

asyncio.run(main())
```

## Publish

```python
import asyncio, moq

async def main():
    # opus_init_bytes, payload, pts, and rgba come from your encoder or capture source.
    async with moq.Client("https://cdn.moq.dev/anon") as client:
        # Hidden until announced, so viewers find a filled catalog. Hold the route: dropping it retracts it.
        route = client.route("my-stream.hang", hidden=True)
        broadcast = route.broadcast

        # Already-encoded frames: the catalog is filled from the bitstream
        audio = moq.media.TrackProducer.audio(broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_init_bytes))
        audio.write_frame(payload, moq.media.CatalogProducer(broadcast).now())

        # Or raw pixels, encoded inside the binding (VideoToolbox, Media Foundation, NVENC, openh264)
        catalog_producer = moq.media.CatalogProducer(broadcast)
        video = await moq.video.Producer.open(
            catalog_producer,
            moq.video.EncoderInput(format=moq.video.PixelFormat.rgba(), width=1280, height=720, framerate=moq.video.FrameRate(numerator=30000, denominator=1001)),
            moq.video.EncoderOutput(codec=moq.video.Codec.h264()),
            track="camera",
        )

        # Raw bytes and JSON
        events = broadcast.publish_track("events")
        events.write_frame(b'{"cmd": "ready"}', moq.Timestamp.unscaled(0))  # untimed: the first group's key
        status_track = broadcast.publish_track("status", moq.TrackInfo(timescale=1_000, compression=moq.Compression.deflate()))
        status = moq.json.SnapshotProducer(broadcast, status_track)
        status.update({"state": "live", "viewers": 42}, status.at_or_after(catalog_producer.now()))

        route.announce()
        # Wait for a viewer to request the first video group.
        await video.demand().refresh()
        await video.write(moq.video.Frame(timestamp=catalog_producer.now(), data=rgba))
        audio.finish()
        await video.finish()
        events.finish()
        status.finish()
        await viewer_done.wait()  # Your app signals when the viewer finishes reading.
        broadcast.close()

asyncio.run(main())
```

## Python specifics

See [What every binding can do](/lib/#what-every-binding-can-do) and [Layers](/lib/layers) for the shared API (`moq`, `moq.media`, `moq.json`, `moq.audio`, `moq.video`).

- **Async & lifecycle**: `async with` on a client/session drains gracefully on clean exit and cancels on exception. Await one `video.write()` at a time per encoder (`moq.Error.Busy` on overlap). Drop decoded `moq.video.Consumer` frames promptly to avoid stalling hardware decoder buffers.
- **Fork before using moq**: a process forked after its parent used moq can't use it, and every new call raises `RuntimeError`. Fork first (importing moq and building a config are fine), or start workers with `multiprocessing.get_context("spawn")`, since `fork` is the Linux default before Python 3.14.
- **Timestamps**: exact `moq.Timestamp(value, scale)` records (or `Timestamp.unscaled(key)` on untimed tracks); use `CatalogProducer.now()` for the broadcast clock, and `track.at_or_after(timestamp)` (also on JSON snapshot and window producers) to move a repeated or rewound reading past the newest group.
- **Every message**: by default a raw track serves only its newest group, so a chat or event log silently loses most messages. To deliver them all, set both sides: `TrackInfo(max_age=None)` on the publisher and `Subscription(ranges=[moq.Range(start=moq.Timestamp.unscaled(0))])` on the subscriber, a range starting at time 0 on any track. Iterate the track and read every frame of each group for publish order: the track's `read_frame()` returns only a group's first frame, and `recv_group()` returns held groups newest first. Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Stats**: `session.stats()` reports `version`, `rtt`, `estimated_send_rate_bps`, `bytes_sent`, `bytes_received`, `bytes_lost`, `packets_sent`, `packets_received`, `packets_lost`, and `datagrams_unrouted` (`None` when unavailable). Use `session.recv_bandwidth()` or `session.viewers()` for receive-rate estimates.
- **Errors**: check `moq.is_auth(err)` and `moq.retry(err)` (`Retry.SAME`, `Retry.REROUTE`, `Retry.NEVER`); inspect `err.reason` and `err.details`. Exceeding relay [session limits](/bin/relay/config#session-and-peer) reports `ProtocolKind.TOO_MANY_REQUESTS`.

## Reference

- [Python API reference (HTML)](/lib/py/api/index.html){target=""}
- Source & examples: [`py/moq-rs`](https://github.com/moq-dev/moq/tree/main/py/moq-rs)
- Raw UniFFI bindings: [`moq-ffi`](https://pypi.org/project/moq-ffi/) on PyPI
