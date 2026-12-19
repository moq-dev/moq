---
title: Python
description: Async pub/sub for Python via the moq-rs package
---

# Python

[![PyPI](https://img.shields.io/pypi/v/moq-rs)](https://pypi.org/project/moq-rs/)

`moq-rs` on PyPI (the `moq` name was taken), imported as `moq`. It wraps the
generated `moq-ffi` bindings in asyncio: async context managers for sessions,
async iterators for announcements, groups, and frames, and no `Moq` prefixes.
Python 3.11+, with wheels for Linux x86\_64/aarch64, macOS arm64, and Windows
x64.

`moq.media` owns catalog snapshots, encoded-media importers, and container consumers.
Use `Named(name)` or `Requested(request)` as the target for `TrackProducer.audio` / `.video`.
`CatalogProducer(broadcast)` holds the broadcast weakly and owns catalog properties and sections;
its writes fail with `Error.Closed` after the broadcast closes or is released.
Share `media.Timebase(broadcast)` through `ContainerInit` when several imports use one
source timeline; omitting it keeps an independent offset. A timebase belongs to its
broadcast and does not keep it open. `ContainerProducer` takes chunks split anywhere,
so a raw byte stream needs no other importer.
`ContainerFormat.fmp4()` splits each fragment into one frame per sample.
Media timestamps are exact `moq.Timestamp(value, scale)` records, so a 90 kHz tick survives a read and republish.
`Timestamp.from_timedelta` is exact; `.to_timedelta()` rounds down to a whole microsecond.
Every write takes a timestamp, and the library never substitutes zero or now.
JSON consumers yield `moq.json.Timed(value, timestamp)`; a snapshot consumer yields each state in order,
and `await consumer.latest()` skips to the newest. A window consumer's value is a `WindowEventPush`, `WindowEventPop`, `WindowEventSkip`, or `WindowEventUnknown` (an event this version cannot name; read past it).
A raw track with a `None` timescale is untimed: each frame carries `moq.Timestamp.unscaled(key)`, its group's key, whose `scale` is `None`.
`TrackInfo(compression=moq.Compression.deflate())` sends each group DEFLATE-compressed to `moq-lite-07` peers; other peers, and every reader here, get the original frames. Set it on JSON tracks.
The JSON producers' `update`, `append`, `push`, and `pop` require a `timestamp` on the broadcast clock, the epoch every track in the broadcast shares, so their track needs a timescale.
Whole-frame media writes require caller time; container imports keep their own timeline handling.
Timed raw/data tracks require caller-supplied timestamps. Use `CatalogProducer.now()` to stamp a locally
created event on the broadcast clock; reading it fixes that clock for later media producers.
For arrival-order reads, decode each group from `TrackConsumer.recv_group()` with
`media.GroupConsumer(group, id, rendition)`; frames carry container media time as they land.

```bash
pip install moq-rs      # or: uv add moq-rs
```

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

Raw video encoders take an exact numerator/denominator frame rate, such as 30000/1001. Their calls are async and take one at a time: await each `write` before the next (an overlapping call raises `moq.Error.Busy`), and drop frames a capture source produces faster than the encoder takes them. Pass the publication track name to the producer, alongside its input and codec settings. For simulcast, give each rendition the next one down as `lower`: it stops encoding, advertised as disabled, while its bandwidth grant cannot fund it, and resumes once the grant recovers. A rung only disables while the session probes for bandwidth, which on native transports takes kuic with BBR3. A pre-encoded `media.TrackProducer.video` or `media.TrackStreamProducer.video` takes `lower` too, of either kind, which only places it one priority below; follow its reservation with `RateControl`, and while it reports disabled, drop the frames, call `set_enabled(False)` after a `discontinuity()`, and `set_enabled(True)` on the keyframe that resumes it. A `TrackStreamProducer` finds its own frames: `set_enabled(False)` drops what is written to it, and after `set_enabled(True)` it resumes at the stream's next keyframe.

## Things to know

The rest of the [shared feature list](/lib/#what-every-binding-can-do) maps
one to one; the API reference has the names, and [Layers](/lib/layers)
shows which module holds each.

- **Context managers.** `async with` on a client or session awaits a graceful shutdown when the body exits cleanly, and cancels at once when it raises, so your exception survives. A body that cancelled the session raises the cancel's error on exit.
- **Audio groups by time.** Video groups at its keyframes; audio closes a group on the frame that brings it to about 100 ms, so a relay keeps one stream (group) per 100 ms rather than one per packet. Frames forward as they are written either way. `cut()` closes a group early, such as at a segment boundary.
- **Timeline breaks.** On a seek or pause, call `discontinuity()`, then keep timestamps moving forward and resume video on a keyframe.
- **Media reads.** `media.TrackConsumer`, `moq.audio.Consumer`, and `moq.video.Consumer` yield, in order, frames, a `Gap` where media was lost, an `End` where the publisher stopped its encoder, and an `Unknown` for a read kind this version cannot name, which carries no media. A gap breaks continuity. An encoder end is not stream EOF: following frames before its endpoint are the old encoder's drain; the first at or past it starts fresh. Decoders default to `moq.media.DecodeStart.OLDEST`, which reaches back as far as the maximum delay (zero by default) plus any audio warmup allows. Set `delay=moq.Delay(min=None, max=None)` in the decoder output to decode every cached group. Live players use `start=moq.media.DecodeStart.LATEST` to join at the playout delay plus any audio warmup, subject to the same limits.
- **Decoded frames hold decoder buffers.** Drop each frame from a `moq.video.Consumer` promptly, or the decoder stalls. `resize` is best effort, so read each frame's `width()` and `height()`.
- **Closing.** `session.shutdown()` requests a drain immediately; `await session.closed()` waits up to one second and reports its result. `cancel(code)` closes at once. A drain requested after a cancel reports the cancel's error. Finish or close live tracks first. moq-lite-05 and newer wait for the peer to receive finished tails; older Lite versions and IETF wait only for transport ACKs.
- **Ending cleanly.** When the input ends, finish every track, then call `finish()` on its `moq.media.CatalogProducer` to finish the catalog, which ends the content. The broadcast stays announced and keeps serving the finished tracks, so a subscriber still catching up can drain them, until `broadcast.close()` takes it offline. How long to keep it up is yours to decide. A track still open at the close ends with `Unroutable` (`Internal` over moq-transport, which has no such code), and one released without a finish ends cleanly while nobody reads it; a reader still reading reads `Dropped` as below unless a request handler served the track: then the next request for the track serves the reader while a request handler is live. That handler must accept it with the info the track was first accepted with: another info ends the track with `MalformedTrack`. Serve an encoder's track with `moq.video.Producer.requested()` or `moq.audio.Producer.requested()`, given the request and the settings the track was first served with: `MalformedTrack` catches only a changed track info, not changed codec settings, which its readers decode with. Published upfront, with no handler, or once the producer serving that request is released too before another reader joins, the reader reads `Dropped` in process, or `Internal` across the wire. A media container producer is the exception: finish it, since releasing it unfinished ends its tracks with `Dropped`. A JSON stream or window is renewed like any other track, but a next producer would start its records over, so don't release and recreate one a reader may still want under the same name: keep its producer while idle, or publish a fresh one under a new name or broadcast. Readers follow a publisher's runs by announcement, not by that error: see [identity and recovery](/concept/identity).
- **Stats.** `session.stats()` reports `rtt`, `estimated_send_rate_bps`, and the byte and packet counters (`bytes_sent`, `bytes_received`, `bytes_lost`, `packets_sent`, `packets_received`, `packets_lost`), and `datagrams_unrouted`, the datagrams received for a subscription with no datagram track, reported only on moq-lite 05 and later, which carry datagrams. A field is `None` when the transport does not report it, which is not the same as zero. `version` names the negotiated protocol. Entering a client returns once the first session is established, and raises the first dial's error instead, such as a refused credential; it never retries that dial. After that, read the session's coherent `state()` snapshot and wait with that snapshot's revision to observe reconnects. Each watcher keeps its own revision. Hold the owned `BandwidthConsumer` returned by `session.recv_bandwidth()` to receive bandwidth estimates. `rate()` reads the current estimate in bits per second and `rate_changed()` waits for a new one. Release the consumer or call `cancel()` when finished; releasing the last consumer stops PROBE; the session and stats snapshots do not request it. Client consumers survive reconnects and report no estimate while disconnected.
- **Viewers.** `session.viewers()` divides the receive estimate among the broadcasts you watch. `watch(max_bps)` returns a `Viewer` claiming up to a ceiling, the bitrate of the largest rendition you would switch to; its `rate()` reads that viewer's fair share in bits per second, `None` while there is no estimate (keep the current rendition), and `update(max_bps)` changes the ceiling. Holding a viewer requests the estimate like `recv_bandwidth()`, and dropping it or calling `cancel()` releases the claim. The session sends the summed ceilings as its PROBE target; `set_target(bps)` overrides that, `0` sends none, and `None` follows the viewers again. Ceilings or a target past 2^53 - 1 bps, the most a PROBE target carries, raise `moq.Error.OutOfRange`.
- **Authorization.** On `moq-lite-07`, the default, `async for grant in session.grants()` yields the `Grant` the relay sent back and each change, `None` until it answers and while a client session reconnects. `grants().grant()` reads it once; cancelling or leaving an `async with` releases the wait.
- **Tokens.** Pass `tokens=[...]` instead of putting the credential in the URL. The first is the connection credential, sent in SETUP and, while an offered version can't carry it there (lite before 07), as the URL's `?jwt=`; each other token widens the grant over AUTH. `session.tokens().set([...])` replaces a client session's tokens before they expire: the next dial presents them, a live AUTH session at once. `await tokens.answered()` returns once the relay accepts them and raises its refusal with the relay's code. A `?jwt=` already in the URL stays the connection credential, which is how to reach a relay older than this release. Use `async for status in tokens.watch(token)` to follow one token's verdict and grant through revocation. `await watch.next()` returns the current status first, then waits for changes. `watch.status()` peeks without advancing the watch. For a per-request token, `session.credential(token)` returns a `Credential` that `route.set_auth(credential)` or `claim.set_auth(credential)` names; setting a new one renews the announcement in place. Only the session that minted it carries it, a client session across its reconnects; another session announcing the same route uses its own scope. On moq-transport `answered` resolves at once, since only the request carries the token; on moq-lite the token rides AUTH instead (07 only, unsupported before), so `answered` is the peer's verdict and the grant joins the whole session's, not only the named route's. `await credential.answered()` raises the peer's refusal, and `credential.cancel()` withdraws it unless a route or claim still names it.
- **Errors.** Read diagnostic payloads from `reason` and structured protocol failures from `details`.
- **Catalog timing.** Each catalog a `CatalogConsumer` yields carries the `timestamp` it takes effect at on the broadcast's media timeline. `CatalogConsumer.subscribe(broadcast)` reads only the newest catalog; a player that holds each update until its media reaches that time passes its playout `delay=` instead, and reads in order every update it may still need.
- **Disabled renditions.** Audio and video convenience decoders reject a catalog configuration with `enabled: false`. Select an enabled rendition from the latest catalog before opening a decoder. Among the video renditions you can decode, prefer the highest `preference`; `0` is the default and `-1` marks a compatibility transcode. Audio and video subscribe setup returns `moq.Error.UnsupportedConfig` when the decoder refuses the codec, layout, or description; a player can then try its next ranked rendition. Decoder faults and later peer or decode failures do not report that setup refusal.
- **Subscription defaults.** A bare `moq.Subscription()`, passing no subscription, and `moq.Subscription.default()` all mean moq-net's defaults, whose zero `delay` starts at the newest group and skips a superseded one at once. Pass `delay=moq.Delay(max=None)` for no subscriber limit, or `min=None` to leave the target latency unstated. Decoders take the same `moq.Delay`.
- **Track demand.** Obtain a dynamic track request’s `demand()` before accepting it to watch subscribers through the handoff to its producer. The watch does not keep the track alive and ends when the track closes or the request is rejected. Raw tracks and audio retain recent writes for late subscribers. A video encoder with no lower rendition drops unwatched writes and closes until the next viewer. Wait for demand before feeding a finite clip. To end a track nobody wants, release its producer once `wanted_changed()` returns `False` by dropping every reference to it (`del producer`), which frees it at once; a subscriber that joined since reads `Dropped`, unless the producer served a track request and a request handler is live, which the next request for the track then serves.
- **Group refresh.** `await demand().refresh()` returns once a subscriber asks for a new group: the first group of a track with none, or a join judged by `TrackInfo(refresh=moq.TrackRefresh(...))`. Write a group starting with a keyframe or snapshot, which answers it, then wait again. `ratio` asks on a join once the newest group has grown past that many times its first frame; `interval` has a request wait until the newest group is that old, which caps how often you make groups however many subscribers ask. A subscriber asks with `await consumer.refresh()`, which returns once the request is sent (forwarded upstream, or read by a local publisher); cancelling the task first withdraws it.
- **Relaying.** An origin that relays between sessions, such as one a server takes as both `publish` and `consume`, needs `proxy`: `moq.OriginProducer(proxy=True)`. On moq-lite-07 an origin otherwise sends a peer only the broadcasts published on it, not those it learned from its other sessions; older versions forward both either way.

## Runtime

Native I/O and background tasks run on a Tokio worker pool. Calls awaited by the
host still poll in place; independent native wake callbacks can run concurrently.
The generated bindings wake Python futures through the asyncio event loop. The
package exit hook joins native workers before interpreter finalization.
A panic in a native background task reaches the pending and later fallible calls
of every object that depends on it as a task error; other objects keep running.

A session closed for exceeding the relay's request caps reports the protocol
kind `ProtocolKind.TOO_MANY_REQUESTS`. Reduce
the simultaneous announcements or subscriptions, or ask the relay operator
to adjust the [session limits](/bin/relay/config#session-and-peer), before
reconnecting with the same workload.
A session closed because its credential expired reports `ProtocolKind.EXPIRED`, and a request refused for an expired token raises `Error.Expired`; refresh the token before retrying. Malformed credentials report `ProtocolKind.MALFORMED_AUTH_TOKEN`; correct the token before reconnecting with it.
A catalog that needs a newer moq-hang draft than this build reads raises `Error.UnsupportedCatalog`; upgrade the library to read it.
After a failed request, `moq.retry(err)` says whether to ask the same source again (`Retry.SAME`), find another route (`Retry.REROUTE`), or give up (`Retry.NEVER`). A session close answers `SAME` whatever its code, so check `moq.is_auth(err)` before reconnecting.

## Reference

- [Python API reference (HTML)](/lib/py/api/index.html){target=""}
- Source and examples: [`py/moq-rs`](https://github.com/moq-dev/moq/tree/main/py/moq-rs)
- Raw bindings: [`moq-ffi`](https://pypi.org/project/moq-ffi/) on PyPI, for the unwrapped API
