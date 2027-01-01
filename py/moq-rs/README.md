# moq

Python bindings for [Media over QUIC](https://github.com/moq-dev/moq): real-time pub/sub with built-in caching, fan-out, and prioritization, on top of QUIC.

Installed as [`moq-rs`](https://pypi.org/project/moq-rs/) (the `moq` name is taken on PyPI), imported as `moq`.

It wraps the auto-generated [`moq-ffi`](https://pypi.org/project/moq-ffi/) UniFFI bindings with a Pythonic API: no `Moq` prefixes, async iterators, context managers, and simplified connection setup. At session setup it negotiates either the `moq-lite` or `moq-transport` wire protocol.

## Installation

```bash
pip install moq-rs

# or with uv
uv add moq-rs
```

This pulls in the `moq-ffi` native bindings automatically. `moq-rs` is pure Python and is versioned independently of `moq-ffi`; it floats to the latest compatible `moq-ffi` patch.

## Quick Start

### Subscribe to a stream

```python
import asyncio
import moq


async def main():
    async with moq.connect("https://cdn.moq.dev/anon") as client:
        async for event in client.announced():
            if not isinstance(event, moq.AnnounceEventPresent):
                continue  # AnnounceEventAbsent
            # A route covers a prefix and carries no broadcast, so resolve the path.
            broadcast = await client.request(event.announce.prefix)
            catalog = await moq.media.catalog(broadcast)

            for id, audio in catalog.audio.items():
                frames = await moq.media.TrackConsumer.subscribe(broadcast, id, audio)
                async with frames:
                    async for frame in frames:
                        if isinstance(frame, moq.media.MediaFrame):
                            print(f"Got frame: {len(frame.payload)} bytes, ts={frame.timestamp}")
                        else:
                            print("Media break:", frame)


asyncio.run(main())
```

### Publish a stream

```python
import asyncio
import moq


async def main():
    async with moq.Client("https://cdn.moq.dev/anon") as client:
        # Hidden until announced, so viewers find a filled catalog.
        route = client.route("my-stream", hidden=True)
        broadcast = route.broadcast

        # Publish an Opus audio track (init bytes from your encoder)
        audio = moq.media.TrackProducer.audio(
            broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_init_bytes)
        )

        # Write frames; audio closes a group (one QUIC stream) once it holds 100 ms.
        audio.write_frame(payload, timestamp=moq.Timestamp(0, 1_000))
        audio.write_frame(payload, timestamp=moq.Timestamp(20, 1_000))

        # Each route mints a fresh identity, so viewers see a restart as a new stream.
        route.announce()

        # Stay online so late viewers can read the audio while the catalog retains it.
        audio.finish()
        await viewer_done.wait()  # Your app signals when the viewer finishes reading.
        broadcast.close()


asyncio.run(main())
```

### Host a server

```python
import asyncio
import moq


async def main():
    # Serve every session from one origin; without one, each session gets its own.
    origin = moq.OriginProducer()
    async with await moq.Server.listen(
        "127.0.0.1:4443",
        tls=moq.ServerTls.GENERATE(["localhost"]),
        origins=moq.SessionOrigins.SEPARATE(publish=origin),
    ) as server:
        route = origin.route("hello", hidden=True)
        track = route.broadcast.publish_track("events")
        route.announce()
        print(f"listening on https://{server.local_addr}")

        sessions = []
        async for request in server:
            safe_path = request.path.split("?", 1)[0]
            safe_url = request.url.split("?", 1)[0] if request.url else None
            print(f"  + {request.transport} {safe_path} from {safe_url}")
            sessions.append(await request.accept())


asyncio.run(main())
```

Reject a request instead of accepting it with `await request.reject_unauthorized()`, or `await request.reject(code)` for an application error code.

### Advanced: Manual origin wiring

For full control over the origin topology:

```python
import moq

origin = moq.OriginProducer()
client = moq.Client(
    "https://cdn.moq.dev/anon",
    origins=moq.SessionOrigins.SHARED(origin),
)
```

## API

### Connection

- **`connect(url, *, bind=None, versions=(), timeout=None, race=None, resolution_delay=None, tls=None, quic=None, websocket=None, mode=None, healthy=None, implementation=None, origins=None)`**. Shorthand for `Client(...)`; use as `async with moq.connect(url) as client:`. The names and nesting mirror moq-ffi's `MoqClientConfig`.
- **`Client(url, *, ...)`**, taking the same arguments. Async context manager for connecting to a relay. Entering returns once the first session is established, and raises the first dial's error (such as a refused credential) instead of retrying it, unless the relay is out of capacity (`TOO_MANY_REQUESTS`).
  - `versions`. Protocol versions to offer, most preferred first (e.g. `"moq-lite-03"`); empty offers all, which `versions()` lists.
  - `timeout`, `race`, `resolution_delay`. Bound one connect attempt (zero is refused; `timeout=moq.Bound.UNLIMITED()` waits forever) and pace Happy Eyeballs.
  - `tls=ClientTls(...)`. Certificate trust and the optional mTLS identity:
    - `trust=ClientTrust.SYSTEM()`. Verify against platform roots. Use `ClientTrust.ROOTS(paths, system=False)` for PEM roots, `ClientTrust.FINGERPRINTS(hashes)` to pin a certificate, or `ClientTrust.INSECURE()` for local development.
    - `identity=TlsKeyPair(cert="client.pem", key="client.key")`. The certificate and key are paired in one value.
    - `host_name`. Verify the certificate against this name (SNI) instead of the URL's host.
  - `quic=QuicConfig(...)`. QUIC tuning: `max_streams` caps the concurrent streams each side may open, per direction; `idle_timeout` (`moq.Bound.UNLIMITED()` never drops an idle connection locally), `ping_interval` (`None` derives it from the idle timeout; zero is refused), `gso`, `mtu_discovery`, `congestion_control` (a `CongestionControl`: `CongestionControl.kbr()`, `.bbr()`, `.cubic()`, or `.unlimited()`), and `qlog` (a trace directory, which must exist). `keylog=True` writes TLS session secrets to the file `SSLKEYLOGFILE` names, for decrypting a capture; without `SSLKEYLOGFILE` the client or server refuses to build.
  - `websocket=WebSocketConfig.ENABLED(delay=...)` races WebSocket against QUIC. Use `WebSocketConfig.DISABLED()` to turn the fallback off.
  - `mode`, `healthy`. Use `moq.ReconnectMode.ONCE()` for a one-shot dial, or `moq.ReconnectMode.REDIAL(backoff=moq.Backoff(...), goaway=moq.Handover(...), restart=moq.Restart.REDIAL)` to redial. `healthy` controls how long a session must stay up before retry pacing resets on protocols without credential answers.
  - `implementation`. The application's product tokens, such as `"my-app/1.2"`, advertised to the peer ahead of this package's own.
  - `.session`. The established `Session` (or `None` before entering / after exit).
- **`await Server.listen(bind="[::]:443", *, tls, versions=(), quic=None, implementation=None, origins=None)`**. Returns a bound server that is an async context manager and async iterator of incoming `Request`s.
  - `tls=ServerTls.GENERATE(["localhost"])` creates a self-signed identity. Use `ServerTls.FILES([TlsKeyPair(cert="cert.pem", key="key.pem"), ...])` to load paired PEM files.
  - `quic=QuicConfig(...)`, `implementation`. QUIC tuning and product tokens, as for `Client`.
  - `origins`. The origins every session serves from and publishes into. With none, each session gets its own isolated origins. Use `SessionOrigins.SEPARATE(publish=origin)` to serve routes from one origin, or `SessionOrigins.SHARED(OriginProducer(proxy=True))` to relay between sessions, and register routes on it with `origin.route(...)`.
  - `.local_addr`. The bound address (useful when binding to port `0`).
  - `.cert_fingerprints()`. SHA-256 fingerprints of the configured TLS certificates, for `serverCertificateHashes` browser cert pinning.
- **`Request`**. An incoming session, yielded by `async for request in server`.
  - `.url`, `.path`, `.query`, `.transport`. The query-free path is uniform across transports; the root or missing path is `""`. The encoded query may contain credentials.
  - `await .accept(*, origins=None) → Session`. Origins are captured when accept starts; `None` inherits the server's origins (or creates isolated session origins when the server has none). A second response raises `AlreadyResponded`; calls after cancel raise `Cancelled`. Complete the handshake (hold the result to keep the connection alive).
  - `await .reject(code)`. Reject with an application error code, sent verbatim.
  - `await .reject_unauthorized()`. Reject as unauthorized: the credentials don't grant what the session asked for.
  - `.cancel()`. Cancel an in-flight `accept()`/`reject()` call.
- **`Session`**. A connection. Holding it keeps the connection alive; it is also an `async with` context manager that drains on a clean exit and cancels on an error.
  - `await .closed()`. Wait until the session closes.
  - `.cancel(code)`, `session.shutdown()`. Cancel immediately, or request a drain now and await `session.closed()` for its result, including a delivery timeout after one second. moq-lite-05 and newer wait for the peer to receive finished tails; older Lite versions and IETF wait only for transport ACKs.
  - `.publish() → OriginProducer`, `.consume() → OriginConsumer`. The wired origin sides.
  - `.stats() → ConnectionStats`. Snapshot RTT, bandwidth estimates, and byte/packet counters.
  - `.transport`. The negotiated transport, or `None` while disconnected or after close.
  - `.state()` and `await .state_changed(after)`. Read one lifecycle snapshot and wait with its revision; reconnects share the same session.
  - `.allocator() → Allocator`. Divide the send estimate between encoders and app-owned tracks.
  - `.viewers() → Viewers`. Divide the receive estimate between watched broadcasts: `.watch(max_bps) → Viewer` claims up to a ceiling, `Viewer.rate()` reads its slice (`None` while there is no estimate), and dropping or `.cancel()`ing the viewer releases it. The summed ceilings are the PROBE target; `.set_target(bps)` overrides it (`0` sends none, `None` follows the viewers again).
  - `.grants() → GrantConsumer`. On `moq-lite-07`, `.grant()` reads the peer's `Grant` and `async for grant in session.grants()` follows it.
  - `.tokens() → Tokens | None`. A client session's credentials: `.set([...])` replaces them without reconnecting and `await .answered()` raises the relay's refusal. Use `async for status in tokens.watch(token)` to follow one token through revocation. `watch.status()` reads the current status, and `await watch.changed()` waits for a later change.
  - `.credential(token) → Credential`. Present a request token for a route or claim to carry with `.set_auth(credential)`. `await .answered()` raises the peer's refusal (`Unsupported` on moq-lite without AUTH); `.cancel()`, or leaving an `async with`, withdraws it unless a route or claim still names it.

### Publishing

- **`BroadcastProducer()`**. Create a broadcast to publish tracks into.
  - `.requests() → BroadcastRequests`
  - `await moq.video.Producer.open(media.CatalogProducer(broadcast), input, output, *, track=None, bandwidth=None)`. Encode raw video frames inside the binding. Its `write`, `cut`, `set_bitrate`, and `finish` are async: await each before the next (an overlapping call raises `Error.Busy`), and drop frames a capture source produces faster than that.
  - `moq.audio.Producer(media.CatalogProducer(broadcast), input, output, *, track=None, bandwidth=None)`. Encode raw PCM frames. A zero frame duration uses the codec's own frame.
  - `.close()` ends the broadcast for good; a second call is a no-op.
- **`BroadcastRequests`**. Async source of tracks requested by subscribers.
  - `await .requested_track() → TrackRequest | None`. Call `.accept()` on it for a `TrackProducer`, or `.reject(code)` to fail the subscriber. `None` once the broadcast closes.
  - Async iterator yielding `TrackRequest`, ending when the broadcast closes
- **`TrackProducer` / `GroupProducer`**. Write raw payloads with no codec parsing.
  - `.write_frame(payload, timestamp)` writes a payload with its capture time; on a scale-less track (no `timescale`) the timestamp is `Timestamp.unscaled(key)` at the frame's group key.
  - `await .ready(size)` (`GroupProducer`) waits until a frame of `size` bytes fits a window ahead of the fastest reader. Await it before each write for backpressure. A writer that doesn't wait sheds the front of the group instead.
  - `.append_group(payload, timestamp)` (`TrackProducer`) starts the next group with its first frame, at that frame's timestamp, and declares the groups between it and the previous append skipped.
  - `.requests()` (`TrackProducer`) returns a `TrackRequests` that writes out of order: `.create_group(payload, timestamp)` creates a group at any start, below the newest group or not, `.skip_groups(start, end)` skips groups `start` up to the exclusive `end`, and `.drop_groups(start, end)` drops them as not found. Groups below the newest one stay owed to readers while a `TrackRequests` lives; once the last is cancelled, the unproduced ones are skipped. Fresh skips are protected through the publisher's finite Max Age, then up to 1,024 retired skip runs are retained. Once both indexes forget a skip, an old group may be admitted again, so a sufficiently long history handler remains authoritative for retired read verdicts and must preserve skipped keys across replay.
  - `.finish()` ends at the live edge, or past the highest group `.drop_groups` gave up above it; the handle remains for groups below the end until `.close()`.
  - `.abort()` (`GroupProducer`) gives up the group for now: its readers end with a cancel, and a reader still owed it asks the track's requests again. `.skip()` gives it up for good: it will never be produced.
  - `.finish_at(final_start)` declares the first group that will never be produced, failing at or below a group `.drop_groups` gave up; lower groups stay writable through `.requests().create_group(...)`.
  - `.close()` (`TrackProducer`) releases the track without finishing it: a track nobody wants ends cleanly, and a reader that still does reads `Dropped` unless the track served a request, which the broadcast's next request for it then serves.
  - `.largest() -> Position | None` (`TrackProducer`) reports the newest group written, at its newest frame. Datagrams are numbered apart from groups and never move it.

### Media

`moq.media` owns catalogs, encoded-media importers, and container consumers.

- `media.TrackProducer.audio(broadcast, AudioInit(...), *, target=Named())` and
  `.video(broadcast, VideoInit(...), *, target=Named())` import complete encoded frames.
  A `Named(name)` target chooses a name; `Named()` derives a unique name from the format.
  `Requested(request)` takes over a pending subscriber request, whose name is already fixed.
  After `.finish()`, media with a known end stays available until catalog eviction (max age or
  64 finished tracks). Eviction ends its demand. Raw tracks and media with an unknown end
  stay available until broadcast close.
  Video frames state no duration, so pass `.finish(end)` the exclusive end, or it is unknown.
- `media.TrackStreamProducer.video(...)` infers video frame boundaries from a byte stream.
- `media.ContainerProducer(broadcast, ContainerInit(...))` demuxes a container from chunks split anywhere,
  so it also takes a raw byte stream.
  Share `media.Timebase(broadcast)` in the init records for containers on one source timeline;
  omitting it gives each container an independent offset. Timebases belong to one broadcast
  and do not keep it open.
- `media.CatalogProducer(broadcast)` owns `set_video_properties`, `set_section`, and
  `remove_section`. It keeps the broadcast live while held; writes fail with `Error.Closed` once
  the broadcast closes. `.now()` returns its current media time as a `Timestamp` and fixes
  the clock for subsequent producers.
- `await media.CatalogConsumer.subscribe(broadcast)` streams catalog snapshots;
  `await media.catalog(broadcast)` reads one snapshot and releases its subscription.
- `await media.TrackConsumer.subscribe(broadcast, id, rendition, *, subscription=None)`
  decodes live media from a catalog rendition: its ID (catalog key) and its `Video` or `Audio`
  config. It follows the rendition's `broadcast` and `track` itself and yields `MediaFrame`,
  `Gap`, `End`, or `Unknown` (a read kind this version cannot name; read past it). An encoder end is not iterator EOF; media can resume after it.
- `await media.GroupConsumer.fetch(broadcast, id, rendition, start, *, options=None)`
  fetches and decodes exactly one group of a catalog rendition.
- `media.GroupConsumer(group, id, rendition)` decodes a raw group with a catalog rendition's
  container and role, such as one from
  `TrackConsumer.recv_group()` for arrival-order reads, with container media time on each frame
  as it lands.

`media.TrackProducer.write_frame(payload, timestamp)` requires the caller's capture time as a
`Timestamp`; returned `media.MediaFrame.timestamp` uses it too. `demand()` owns the track name and
subscriber waits. `.cut()` draws a group boundary; `.finish()` ends the import.

### Data

`moq.json.SnapshotProducer.update(value, timestamp)`,
`moq.json.StreamProducer.append(value, timestamp)`, and
`moq.json.WindowProducer.push(value, timestamp)` / `.pop(count, timestamp)` require a capture time
on the broadcast clock, read with `media.CatalogProducer.now()`, so their track needs a `timescale`.
A window keeps a sliding run of records a reader can join at any point,
and `.cut()` ends its open group so the next edit opens one restating the window; the catalog has
no window mode, so `WindowProducer` takes only the track.
A raw frame on a scale-less track carries `Timestamp.unscaled` at its group key, but every JSON
write takes a time on the broadcast clock. Publish JSON tracks with
`TrackInfo(compression=moq.Compression.deflate())`: the track compresses each group on the wire, and consumers read it the
same either way. Opaque bytes go on a plain `TrackProducer`.

### Subscribing

- **`BroadcastConsumer`**. Subscribe to tracks within a broadcast.
  - `await .subscribe_track(name, subscription=None) → TrackConsumer`
  - `await .subscribe_track_ordered(name, subscription=None) → OrderedTrackConsumer`
  - `await .subscribe_meta(name, subscription=None) → MetaConsumer`. Each frame's header (declared size and timestamp) without its payload, as a subscription of its own.
- **`TrackConsumer`**. Async iterator of raw groups in arrival order.
  - `await .recv_group() → GroupConsumer | None`. Arrival order, which may be out of start order. Groups already held use the subscription's group order.
  - `.groups()` and `.groups_as_arrived()`. Async iterators over `recv_group()`.
  - `.info() → TrackInfo`
  - `.update(subscription)`. Change delivery priority, staleness, or group range after subscribing.
- **`TrackProducer.consume_ordered()`** and **`OrderedTrackConsumer`**. Choose this at consume or subscribe time for start-order reads.
  - `await .next_group() → GroupConsumer | None` and `async for group in .groups()` read groups in start order.
  - `await .read_frame() → Frame | None` returns the first frame of each group. Empty and failed groups are skipped.
- **`GroupConsumer`**. Async iterator of raw `Frame`s.
  - `.read_frame() -> Frame | None` returns a raw frame, or `None` at the end of the group.
- **`MetaConsumer`**. Async iterator of metadata groups, in arrival order.
  - `await .recv_group() → MetaGroup | None`. Arrival order, as `TrackConsumer.recv_group()`; what the iteration yields.
  - `.info() → TrackInfo`
  - `.update(subscription)`
- **`MetaGroup`**. Async iterator of `FrameHeader`s.
  - `await .next_header() → FrameHeader | None` returns a frame's `size` and `timestamp`; `None` ends the group.

Every handle whose cleanup is `cancel()` is an async context manager, so exiting `async with` releases it: the consumers (`media.CatalogConsumer`, `media.TrackConsumer`, `media.GroupConsumer`, `TrackConsumer`, `audio.Consumer`, `video.Consumer`, `GroupConsumer`, `MetaConsumer`, `MetaGroup`, `json.SnapshotConsumer`, `json.StreamConsumer`, `json.WindowConsumer`, `AnnounceConsumer`, `Following`) and the dynamic sources (`Route`, `Claim`, `BroadcastRequests`, `TrackRequests`).

### Origin (advanced)

- **`OriginProducer(*, cache_capacity_bytes=None, proxy=False)`**. Manage broadcast announcements. Set `cache_capacity_bytes` to bound cached groups under this origin, and `proxy` to forward broadcasts between sessions as a relay does: on moq-lite-07, an origin otherwise sends a peer only the broadcasts published on it.
  - `.consume() → OriginConsumer`
  - `.route(path, *, hidden=False, cost=0, identity=None) → Route`. An exact route owning a new broadcast, visible at once unless `hidden`, under a fresh identity by default. For a stable stream, pass `identity=moq.StableIdentity(id=camera, epoch=run)` to `.route()` or `.claim()`.
  - `.claim(prefix, *, hidden=False, cost=0, identity=None) → Claim`. Claim `prefix` and every path beneath it, yielding the requests there.
- **`Route`**. An exact route on an origin, owning one broadcast. It stays announced while any handle publishing on the broadcast is held (the route, the broadcast, its catalog, or a track producer or request handler). Finishing a media, audio, video, JSON, or datagram producer lets go of the broadcast even while you hold it, so keep another handle to stay announced; a finished raw `TrackProducer` or `media.CatalogProducer` still counts. `.cancel()` retracts it at once, and closing its broadcast ends both.
  - `.broadcast → BroadcastProducer`. The broadcast the route owns.
  - `.identity → Identity`. The stream it serves, minted at creation unless one is named, kept across `withdraw()`, `announce()`, and cancellation.
  - `.announce()`, `.withdraw()`, `.set_cost(cost)`, `.set_auth(credential)`. Show, hide, re-price, or swap its request credential (`None` for the session's scope) in place; `announce`, `set_cost`, and `set_auth` raise `Closed` once the broadcast closed, and a job's `announce` and `set_cost` raise `Unroutable` when it would cost more than its visible claim at the claim's own prefix.
- **`Claim`**. A prefix route on an origin. Hold it: dropping or cancelling it retracts it and rejects the requests still waiting.
  - `.identity → Identity`. The stream it serves, minted at creation unless one is named, and kept whatever its jobs do.
  - `.announce()`, `.withdraw()`, `.set_cost(cost)`, `.set_auth(credential)`. Show, hide, re-price, or swap its request credential (`None` for the session's scope) in place; `announce` and `set_cost` raise `Unroutable` when the claim would cost less than a visible job's route at its own prefix.
  - `await .requested() → BroadcastRequest | None`, or async iteration. Call `.serve(consumer)` to answer with held content under the claim's continuous group starts, `.route(hidden=..., ...)` for the path's own route, a job under an identity of its own (readers that resolved the path through the claim meet it as a new stream), or `.reject(code)` to fail the requester.
- **`OriginConsumer`**. Discover broadcasts.
  - `.announced(prefix) → AnnounceConsumer` (async iterator of `AnnounceEvent`: `AnnounceEventPresent` or `AnnounceEventAbsent`, each carrying an `Announce` whose `.route.identity` names the stream, or `AnnounceEventUnknown` to read past; another identity taking a path over keeps it present, so `follow` the path to see that); lists `prefix` and every path beneath it, while each `Announce.prefix` stays origin-relative
  - `.follow(path, identity=None) → Following` (awaitable, waits until something serves the path, then returns each stream that takes over, or `None` once the path goes offline; an `identity` follows only that stream)
  - `.request(path, identity=None) → BroadcastConsumer` (awaitable; owns discovery and resolves one stream, or raises once synced without a route; an `identity` refuses any other stream)

### Types

- **`media.Catalog`**. `.audio: dict[str, Audio]`, `.video: dict[str, Video]`, `.display`, `.rotation`, `.flip`, and `.timestamp: Timestamp`, where on the media timeline it takes effect. Both section maps hold JSON strings. Read standard sections such as `json.loads(catalog.standard_sections["json"])["tracks"]` when present. Only `.sections` contains application extensions you can republish with `producer.set_section(name, json.loads(value))`.
- **`Timestamp`**. `.value: int` units at `.scale: int | None` units per second, exact at any scale such as 90 kHz. `Timestamp.unscaled(key)` has no scale: on a scale-less track it is a frame's group key or a datagram's key. `Timestamp.from_timedelta(duration)` is exact at microsecond scale; `.to_timedelta()` rounds down to a whole microsecond, and raises `ValueError` when unscaled. A write with a scale of 0 or past `2**62 - 1`, or a value past `2**61 - 1`, raises `Error.TimeOverflow`.
- **`Frame`**. `.payload: bytes`, `.timestamp: Timestamp`. The unit of every write and every raw read; on a scale-less track the timestamp is `Timestamp.unscaled` at the group key.
- **`media.MediaFrame`**. `.payload: bytes`, `.timestamp: Timestamp`, `.keyframe: bool`. The frame variant of a media read. `keyframe` marks a group start or video keyframe; for audio it is true only at a group start.
- **`Datagram`**. `.timestamp: Timestamp`, `.payload: bytes`; on a scale-less track the timestamp is a bare `Timestamp.unscaled(key)`. Delivered only on datagram-capable transports with lite-05 or newer moq-lite.
- **`media.Audio`**. `.codec`, `.sample_rate`, `.channel_count`, `.bitrate`, `.enabled`, `.description`.
- **`media.Video`**. `.codec`, `.coded: Dimensions`, `.display_aspect`, `.bitrate`, `.enabled`, `.framerate`, `.description`. A false `.enabled` means no frames are coming, so don't select the rendition.
- **`Subscription`**. Subscriber delivery preferences: priority, staleness, and optional group range.
- **`TrackInfo`**. Publisher track properties: `priority`, `max_age` (how long a superseded group stays fresh), `refresh`, `timescale`, and `compression`.
- **`TrackRefresh`**. When a subscriber asks the publisher for a new group: a join past `ratio`, waiting out `interval`. `TrackDemand.refresh()` waits for the request.
- **`Identity`**. Names one continuous stream at a path. `Identity.parse(text)` names one (an empty `text`, or one longer than 256 UTF-8 bytes, raises `Error.InvalidIdentity`); `.text()` and `str()` give its text, and `.is_minted()` tells whether a session minted it for a route whose wire (moq-lite 06 or older, or moq-transport) carries none. Identities compare and hash by text and that flag, so pass back an announced identity as is, not `Identity.parse` of its text, to pin its stream.
- **`media.Dimensions`**. `.width: int`, `.height: int`.
- **`media.Container`**. The catalog container enum, carried on each `Video`/`Audio` record.

### Logging and errors

- **`log_level(level="info")`**. Set the log level of the underlying Rust layer (`"error"`, `"warn"`, `"info"`, `"debug"`, `"trace"`), which writes to stderr. Errors are logged until you call it, once per process. `RUST_LOG` overrides it, and `RUST_LOG=off` logs nothing.
- **`Error`**. The exception raised by all operations. Catch a specific case via its variants, e.g. `except moq.Error.AlreadyResponded:`, `except moq.Error.Cancelled:`, or `except moq.Error.Busy:` when a call races an in-flight read on the same handle. Local mistakes have their own: `Error.Invalid` for a timestamp that does not fit its track (its reason names the fix) and `Error.Duplicate` for a track name already taken. A dial that may work later raises `Error.Connect`; one that never will raises `Error.Refused`.
- **`is_shutdown(err)`**. True for `Cancelled` and `Closed`, which arise from graceful shutdown rather than an actual failure. Use it to break out of an `async for` without treating the expected end-of-stream error as a problem.
- **`is_auth(err)`**. True for `Unauthorized` (HTTP 401), `Forbidden` (HTTP 403), and `Expired` (a request token expired), and for a protocol Unauthorized, Expired, or MalformedAuthToken session close or track revocation. Retrying without new credentials won't help, so surface these rather than reconnect.
- **`protocol_error(err)`**. The structured protocol failure (session or stream scope, verbatim wire code, known kind) when the peer sent one.
- **`retry(err) → Retry | None`**. What to do after a request failed: `Retry.SAME` asks the same source again, `Retry.REROUTE` needs another route, and `Retry.NEVER` repeats on every attempt. `None` when `err` is not a moq `Error`. A session close answers `SAME` whatever its code, so check `is_auth` before reconnecting.

## See Also

- [`moq-ffi`](https://pypi.org/project/moq-ffi/). The raw UniFFI bindings this package wraps. Use it directly only if you need the unwrapped `Moq`-prefixed API.
- [MoQ project](https://github.com/moq-dev/moq). Full monorepo with Rust server, TypeScript browser lib, and more.

## Datagram tracks

Create a separate live track with `broadcast.create_datagrams(name, info)` and subscribe
with `broadcast.consume().datagrams(name)`. The `DatagramProducer` writes with
`write(payload, timestamp)` (on a scale-less track, a bare `Timestamp.unscaled(key)`), and the `DatagramConsumer`
reads with `await recv()` or async iteration. Demand is aggregate subscriber `priority()` /
`await priority_changed(last)`; `broadcast.requests().datagrams()` handles on-demand tracks, and its
`await requested()` returns `None` (ending iteration) once the broadcast closes.
Keep payloads below the path MTU. Delivery needs a datagram-capable transport and lite-05 or
newer, without a stream fallback. Stream tracks of the same name are independent.

On lite-05/06, a local datagram handler is asked for an on-demand name without waiting
for the stream handler, and answers it unless a stream track of that name is published. A
relayed broadcast asks its upstream for the datagram track only once the stream track is
not found. lite-07 uses independent requests.
