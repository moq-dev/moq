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

To read one known broadcast instead, follow its path. This prints the JSON that the publisher below writes to `status`, and moves to the new run when the publisher restarts:

```python
import asyncio, moq

async def read(broadcast: moq.BroadcastConsumer):
    async for status in moq.json.SnapshotConsumer(broadcast, "status"):
        print(status.value)

async def main():
    async with moq.Client("https://cdn.moq.dev/anon") as client:
        reader = None
        async with client.follow("my-stream.hang") as following:
            while True:
                # Each new run, or None while offline. Keep waiting here while reading: a
                # publisher that crashed can leave its last run open after the next one starts.
                broadcast = await following.available()
                if reader:
                    reader.cancel()
                reader = asyncio.create_task(read(broadcast)) if broadcast else None

asyncio.run(main())
```

`SnapshotConsumer` skips to the newest state. For a log where every record matters, pair `moq.json.StreamProducer` with `moq.json.StreamConsumer`.

## Publish

```python
import asyncio, moq

async def main():
    # opus_init_bytes, payload, pts, and rgba come from your encoder or capture source.
    async with moq.Client("https://cdn.moq.dev/anon") as client:
        # Hidden until announced, so viewers find a filled catalog.
        route = client.route("my-stream.hang", hidden=True)
        broadcast = route.broadcast

        # Already-encoded frames: the catalog is filled from the bitstream
        catalog_producer = moq.media.CatalogProducer(broadcast)
        audio = moq.media.TrackProducer.audio(broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_init_bytes))
        audio.write_frame(payload, catalog_producer.now())

        # Or raw pixels, encoded inside the binding (VideoToolbox, Media Foundation, NVENC, openh264)
        video = await moq.video.Producer.open(
            catalog_producer,
            moq.video.EncoderInput(format=moq.video.PixelFormat.rgba(), width=1280, height=720, framerate=moq.video.FrameRate(numerator=30000, denominator=1001)),
            moq.video.EncoderOutput(codec=moq.video.Codec.h264()),
            track="camera",
        )

        # Raw bytes and JSON
        events = broadcast.publish_track("events")
        events.append_group(b'{"cmd": "ready"}', moq.Timestamp.unscaled(0)).finish_at(1)  # untimed: group key 0, ending at 1
        status_track = broadcast.publish_track("status", moq.TrackInfo(timescale=1_000, compression=moq.Compression.deflate()))
        status = moq.json.SnapshotProducer(broadcast, status_track)
        status.update({"state": "live", "viewers": 42}, catalog_producer.now())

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

## TLS and WebSocket fallback

Clients trust system roots by default. To use a local server with a self-signed certificate,
pin its SHA-256 fingerprints. The optional `host_name` sets the TLS SNI name.

```python
import moq

async def local_server():
    server = await moq.Server.listen("127.0.0.1:0", tls=moq.ServerTls.GENERATE(["localhost"]))
    trust = moq.ClientTrust.FINGERPRINTS(server.cert_fingerprints())
    client = moq.Client(
        f"https://{server.local_addr}",
        tls=moq.ClientTls(trust=trust, host_name="localhost"),
        websocket=moq.WebSocketConfig.DISABLED(),
    )
    return server, client
```

Run `server.serve()` concurrently with the client and close the server when finished.
To load PEM files, pass `moq.ServerTls.FILES([moq.TlsKeyPair(cert="cert.pem", key="key.pem")])`.
Omit `websocket` for the default fallback or set `moq.WebSocketConfig.ENABLED(delay=...)` to adjust QUIC's head start.

## Python specifics

See [What every binding can do](/lib/#what-every-binding-can-do) and [Layers](/lib/layers) for the shared API (`moq`, `moq.media`, `moq.json`, `moq.audio`, `moq.video`).

- **Async & lifecycle**: `async with` on a client/session drains gracefully on clean exit and cancels on exception. Configure reconnect policy with `moq.ReconnectMode` (`ONCE` or `REDIAL`), origin sharing with `moq.SessionOrigins`, and encoder color/latency presets with `moq.video.Color` / `moq.video.Preset`. Await one `video.write()` at a time per encoder (`moq.Error.Busy` on overlap). Drop decoded `moq.video.Consumer` frames promptly to avoid stalling hardware decoder buffers.
- **Fork before using moq**: a process forked after its parent used moq can't use it, and every new call raises `RuntimeError`. Fork first (importing moq and building a config are fine), or start workers with `multiprocessing.get_context("spawn")`, since `fork` is the Linux default before Python 3.14.
- **Timestamps**: exact `moq.Timestamp(value, scale)` records (or `Timestamp.unscaled(key)` on untimed tracks); use `CatalogProducer.now()` for the broadcast clock.
- **Every message**: by default a raw track serves only its newest group, so a chat or event log silently loses most messages. To deliver them all, set both sides: `TrackInfo(max_age=None)` on the publisher and `Subscription(ranges=[moq.Range(start=moq.Timestamp.unscaled(0))])` on the subscriber, a range starting at time 0 on any track. Iterate the track and read every frame of each group for publish order: the track's `read_frame()` returns only a group's first frame, and `recv_group()` returns held groups newest first. Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Stats**: `session.stats()` reports `version`, `rtt`, `estimated_send_rate_bps`, `bytes_sent`, `bytes_received`, `bytes_lost`, `packets_sent`, `packets_received`, `packets_lost`, and `datagrams_unrouted` (`None` when unavailable). Use `session.recv_bandwidth()` or `session.viewers()` for receive-rate estimates.
- **Refused publishes**: a broadcast whose name is outside your token's grant never reaches subscribers, and no call raises. The only sign is an error on stderr, where native errors go unless you call `moq.log_level()` or set `RUST_LOG`.
- **Errors**: check `moq.is_auth(err)` and `moq.retry(err)` (`Retry.SAME`, `Retry.REROUTE`, `Retry.NEVER`); inspect `err.reason` and `err.details`. Exceeding relay [session limits](/bin/relay/config#session-and-peer) reports `ProtocolKind.TOO_MANY_REQUESTS`.

## Reference

- [Python API reference (HTML)](/lib/py/api/index.html){target=""}
- Source & examples: [`py/moq-rs`](https://github.com/moq-dev/moq/tree/main/py/moq-rs)
- Raw UniFFI bindings: [`moq-ffi`](https://pypi.org/project/moq-ffi/) on PyPI
