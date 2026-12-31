# Migrating the Python moq-rs package

How to update your code for each breaking change, newest first.

## 0.22 -> 0.23

### Finished media follows catalog history

A finished media track with a known end now stays available to late subscribers only while the catalog retains it.
The catalog keeps at most 64 finished tracks and checks their max age as media advances or tracks change.
Eviction ends demand, removes the catalog entry and frees the name. Existing readers can drain their data.
A lookup by name can still read cached groups or reach a live track request handler.
Use a new name for new content even after eviction.

Finished raw tracks, JSON windows and media without a known end still stay until broadcast close.
JSON snapshots and streams finished without an end still leave at finish.
This supersedes the [earlier lifetime guarantee for finished media](#finished-tracks-stay-until-the-broadcast-ends-6157).

### Finishing and cutting media takes an optional end ([#15079](https://github.com/moq-dev/moq/pull/15079))

`moq.media.TrackProducer.cut`, `moq.media.TrackProducer.finish` and `moq.video.Producer.finish` accept an `end` `Timestamp`: the exclusive end of the media. A finish's end has to be later than every frame's timestamp, or at least that frame's end when it has a duration, as Opus does. A cut's end only has to reach every frame's timestamp in the group: one right at the greatest closes the group without saying where the track ends. When a finish omits it, the end is known only from the last frame's duration, as with Opus, or a last `moq.media.TrackProducer.cut` with an end past that frame. Otherwise the track stays until broadcast close, as video does: no end is guessed from its framerate. Byte-stream producers take none, as their input carries no timestamps.

### Track consumers split by read order

`TrackConsumer` now reads arrival-order groups with `recv_group()` and `groups()`. Use `BroadcastConsumer.subscribe_track_ordered()` or `TrackProducer.consume_ordered()` for an `OrderedTrackConsumer` with `next_group()` and `read_frame()`. Code that used the old default start-order iteration should choose the ordered method explicitly.

TLS and WebSocket configuration now use typed constructors. Use `ClientTrust.SYSTEM()`, `ROOTS(...)`, `FINGERPRINTS(...)`, or `INSECURE()`, pair client credentials in `TlsKeyPair(cert=..., key=...)`, choose `ServerTls.FILES(...)` or `GENERATE(...)`, and choose `WebSocketConfig.ENABLED(...)` or `DISABLED()`. Empty selections fail during configuration.

### Servers bind in `Server.listen`

Replace `Server(...)` plus an async context entry with `await Server.listen(...)`. The returned
server is already bound. Read `server.local_addr` and `server.cert_fingerprints()` synchronously,
and call `server.close()` when a context manager is not used.

### `Backend.NAMED("openh264")` no longer decodes ([#14783](https://github.com/moq-dev/moq/pull/14783))

Decode with `Backend.SOFTWARE()` or `Backend.NAMED("kodecs-h264")` instead. `"openh264"` still names the software encoder.

### Video encoder settings

Upgrade `moq-rs` with its matching `moq-ffi` package. Omit the new
`video.EncoderInput(color=...)` and `video.EncoderOutput(preset=...)` arguments
to keep inferred color and low latency. Use `video.Color` and `video.Preset`
to override them. Both `video.Encoder` and `video.Producer` now report the
backend and effective settings via `name()` and `applied()`. Both methods
return `None` on a producer while no encoder is open.

### Local mistakes and refused dials have their own errors ([#14799](https://github.com/moq-dev/moq/pull/14799))

- `Error.Invalid` replaces `Error.Protocol` (kind `TIMESTAMP_MISMATCH`) for a timestamp you wrote that does not fit its track, and for a scaled `Range` time. It also replaces `Error.Codec` (encoded) and `Error.Mux` (raw) when a media write goes back before the previous group, and `Error.Codec` for an unscaled encoded frame. Its message names the fix. `Error.Protocol` still reports a peer's mismatch.
- `Error.Duplicate` replaces `Error.Internal`, `Error.Media`, and `Error.Codec` for a track name the broadcast already holds.
- `Error.Refused` replaces `Error.Connect` when dialing again cannot work, such as a URL no transport dials or a 404. Fix the URL instead of retrying; `retry(err)` answers `NEVER` for it, and `SAME` for `Error.Connect`.

```python
# Before
except moq.Error.Protocol:
    timestamp = later(timestamp)
# After
except moq.Error.Invalid:
    timestamp = later(timestamp)
```

## 0.22.0 -> 0.22.1

### Python 3.11 is the minimum ([#11817](https://github.com/moq-dev/moq/pull/11817))

`moq-rs` 0.22.1 and `moq-ffi` 0.22.5 require Python 3.11 or newer. On Python 3.10, pip and uv keep resolving the earlier 0.22 patches, which get no further fixes: upgrade the interpreter to move past them.

## 0.5 -> 0.22

`moq-rs` pins the matching `moq-ffi`, so upgrading the wrapper upgrades the bindings with it.

### Media, audio, and video types live in their modules ([#4519](https://github.com/moq-dev/moq/pull/4519), [#5694](https://github.com/moq-dev/moq/pull/5694), [#9920](https://github.com/moq-dev/moq/pull/9920))

The top-level media names are gone from `moq` and `moq.types`:

| 0.5 | Now |
| --- | --- |
| `Audio`, `Video`, `Catalog`, `Container`, `Dimensions`, `VideoHint`, `VideoProperties`, `MediaFrame`, `AudioFormat`, `VideoFormat`, `ContainerFormat` | `moq.media.*`, same names |
| `MediaProducer`, `MediaStreamProducer`, `MediaConsumer`, `MediaGroupConsumer`, `CatalogConsumer`, `ContainerProducer`, `ContainerStreamProducer` | `moq.media.TrackProducer`, `TrackStreamProducer`, `TrackConsumer`, `GroupConsumer`, `CatalogConsumer`, `ContainerProducer` (both) |
| `AudioProducer`, `AudioConsumer`, `AudioFrame`, `AudioCodec`, `AudioSampleFormat`, `AudioEncoderInput`, `AudioEncoderOutput`, `AudioDecoderOutput` | `moq.audio.Producer`, `Consumer`, `Frame`, `Codec`, `SampleFormat`, `EncoderInput`, `EncoderOutput`, `DecoderOutput` |
| `VideoProducer`, `VideoConsumer`, `VideoFrame`, `VideoCodec`, `VideoPixelFormat`, `VideoEncoderInput`, `VideoEncoderOutput`, `VideoEncoderKind`, `VideoDecoderOutput`, `VideoDecodedFrame` | `moq.video.Producer`, `Consumer`, `Frame`, `Codec`, `PixelFormat`, `EncoderInput`, `EncoderOutput`, `Backend`, `DecoderOutput`, `DecodedFrame` |
| `JsonSnapshotProducer`, `JsonSnapshotConsumer`, `JsonStreamProducer`, `JsonStreamConsumer` | `moq.json.SnapshotProducer`, `SnapshotConsumer`, `StreamProducer`, `StreamConsumer` |
| `AnnouncedBroadcast`, `AnnounceUpdate`, `OriginDynamic`, `BroadcastDynamic`, `TrackDynamic`, `GroupRequest`, `Bandwidth`, `ConnectionStatus` | `Following`, `AnnounceEvent`, `Claim`, `BroadcastRequests`, `TrackRequests`, `Fill`, `Allocator`, `ConnectionState` |

### Clients and servers take config records ([#4519](https://github.com/moq-dev/moq/pull/4519), [#6507](https://github.com/moq-dev/moq/pull/6507), [#9920](https://github.com/moq-dev/moq/pull/9920))

`Client` and `connect` take moq-ffi's names and nesting:

| 0.5 keyword | Now |
| --- | --- |
| `tls_verify=False` | `tls=moq.ClientTls(insecure=True)` |
| `tls_roots`, `tls_system_roots`, `tls_fingerprints`, `tls_cert`, `tls_key` | `tls=moq.ClientTls(roots=, system_roots=, fingerprints=, cert=, key=)` |
| `max_streams` | `quic=moq.QuicConfig(max_streams=)` |
| `websocket_enabled`, `websocket_delay` | `websocket=moq.WebSocketConfig(enabled=, delay=)` |
| `reconnect=False` | `once=True` |
| `subscribe=` | `consume=` |

`bind`, `backoff`, and `publish` are unchanged; `versions`, `tokens`, `timeout`, `timeout_unlimited`, `race`, `resolution_delay`, and `implementation` are new. `Server(subscribe=)` is `Server(consume=)`, and servers take `versions`, `quic`, and `implementation`. A value the native side cannot use raises `moq.Error.Config` at construction, including a bad bind address. A zero `timeout`, `QuicConfig.idle_timeout`, `ping_interval`, or `max_streams` is refused: use `timeout_unlimited=True`, `idle_timeout_unlimited=True`, or `None`. `QuicConfig(congestion_control=moq.CongestionControl.bbr())` (or `cubic()`, `unlimited()`) picks the controller.

`moq.Backoff` fields are `timedelta`s and optional: `initial_us`, `max_us`, and `timeout_us` are `initial`, `max`, and `timeout`, and `None` takes the default. `max=timedelta(0)` retries at once and `max_unlimited=True` uncaps the delay. `timeout=timedelta(0)` gives up at the first failure, and the default (`None`) now retries forever where 0.5 gave up after 10 s: pass `timeout=timedelta(seconds=10)` to keep that.

A `Server` with neither `publish` nor `consume` gives each session its own origin instead of sharing one, and `Server.create_broadcast` is gone: create `origin = moq.OriginProducer()`, pass `Server(..., publish=origin)` (and `consume=origin` to share what sessions publish), and call `origin.route(...)`. A request's `set_publish` / `set_consume` are `await request.accept(publish=..., consume=...)`, where `None` inherits the server's origin. `await request.reject(401)` and `reject(403)` no longer mean unauthorized: call `await request.reject_unauthorized()`; `reject(code)` takes an application code.

```python
async with moq.connect(url, tls=moq.ClientTls(insecure=True), consume=origin) as client:
    ...
```

### Client defaults leave the idle timeout unset ([#10367](https://github.com/moq-dev/moq/pull/10367))

Each transport uses its own idle timeout while `QuicConfig.idle_timeout` is `None`. To display the defaults, read `quic` and `qmux` from `moq.idle_timeout_defaults()`; QMux covers WebSocket, TCP, TLS, and Unix sockets. Set `idle_timeout` only for a user override, which applies to both transports.

### Key logging is opt-in ([#5907](https://github.com/moq-dev/moq/pull/5907))

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Pass `quic=moq.QuicConfig(keylog=True)` to `Client`, `connect`, or `Server` as well to capture them; without `SSLKEYLOGFILE` the client refuses to build and the server refuses to listen.

### Connection state ([#9979](https://github.com/moq-dev/moq/pull/9979), [#8478](https://github.com/moq-dev/moq/pull/8478))

`Session.status()` (`ConnectionStatus`) and `epoch()` are `state()`, a `moq.ConnectionState(revision, connects, phase)`, and `await state_changed(after)`, which waits for a revision past `after`. `moq.ConnectionPhase` is `CONNECTING`, `CONNECTED(version)`, `DISCONNECTED`, `MIGRATING(version)`, `CLOSED`, or `UNKNOWN` for a phase this version cannot name; each named phase carries the last `failure`. `connects` is the old `epoch()`.
`connect` still returns once the first session is established, but the first dial is no longer retried: it raises the dial's error, or a relay's refusal of the credential, so retry `connect` yourself if the relay may not be up yet. An established session reconnects with `Backoff` as before.

### Session shutdown drains

`Session.shutdown()` still returns at once, but it now requests a draining close instead of cancelling.
`await session.closed()` waits for the drain and raises delivery failures, and a clean `async with` exit now waits for it too.
Call `session.cancel(0)` to close at once, as `shutdown()` did.
`drain()` is removed: call `session.shutdown()` and then `await session.closed()` instead.

### `Transport` variants

`moq.Transport` loses `IROH` and gains `WEB_TRANSPORT`, `UNKNOWN`, and `TLS`: a WebTransport session reports `WEB_TRANSPORT`, so `QUIC` now means raw QUIC only and a server that admits only `QUIC` refuses every browser, and a `tls://` stream reports `TLS`, not `TCP`.
Check for both `QUIC` and `WEB_TRANSPORT` where you meant any QUIC session.

### Durations are `timedelta`

`Subscription`, `TrackInfo`, `Backoff`, and `ConnectionStats` carry `timedelta`s instead of microsecond integers, dropping the `_us` suffix: `rtt_us` is `rtt` and `Backoff.initial_us` is `initial`. `TrackConsumer.info()` no longer raises.
A string passed where a list of strings belongs (`tls_roots="ca.pem"`) raises `TypeError` instead of splitting into characters.

### "Epoch" means only the publisher epoch ([#5146](https://github.com/moq-dev/moq/pull/5146))

`Session.epoch()` is `state().connects`, and `AudioProducer.reset_epoch()` is `moq.audio.Producer.reanchor()`.

### Publishing goes through one `Route` handle

- `OriginProducer.create_broadcast(path)` and `Client.create_broadcast(path)` are `route(path, *, hidden=False, cost=0, identity=None)`, returning a `moq.Route`; fill its `broadcast`. `Server.create_broadcast` is gone: see "Clients and servers take config records".
- `BroadcastProducer.announce(route)` and `unannounce()` are `Route.announce()` and `withdraw()`; re-price with `set_cost(cost)`. A route is visible at once unless `hidden=True`: pass it and call `announce()` after filling the catalog to keep the old create-then-announce order.
- `OriginProducer.dynamic(prefix, route)` and `OriginDynamic` are `claim(prefix, *, hidden, cost, identity)` and `moq.Claim`. `await requested_broadcast()` is `await requested()`, which returns `None` once the claim is retracted or the origin closes; `update(route)` is gone, use `set_cost`, `announce`, and `withdraw`.
- `BroadcastRequest.accept(broadcast)` is `route(...)`, returning a `Route` for the requested path (pass `hidden=True` to fill it first, then `announce()`), or `serve(consumer)` to answer with a `BroadcastConsumer` you already hold under the claim's identity. A routed job mints its own identity unless its options name one, so a remote reader that resolved the path through the claim is reset onto the job once it announces: read such a path with `follow`.
- `Route.identity` and `Claim.identity` are the stream's `moq.Identity`, minted at creation and kept across `withdraw()` and `announce()`. Pass `identity=moq.StableIdentity(id=id, epoch=epoch)` only for a publisher that continues its group starts across restarts, raising `epoch` on each.

Hold the `Route` (or `Claim`) while the broadcast should stay announced: dropping or cancelling it retracts it, while `broadcast.close()` still ends both.

`moq.Route` now names the handle. 0.5's `Route` record (`hops`, `cost`, `cold`, `anonymous`), which `AnnounceUpdate.route` reported, is `moq.RouteInfo` (`cost`, `identity`, `available`).

### A relaying origin sets `proxy` ([#10595](https://github.com/moq-dev/moq/pull/10595))

Sessions negotiate moq-lite-07 by default, which forwards only an origin's own claims. An application that relays between sessions through one origin creates it with `moq.OriginProducer(proxy=True)`.

### `request` and `follow` name the two resolutions ([#7193](https://github.com/moq-dev/moq/pull/7193), [#7489](https://github.com/moq-dev/moq/pull/7489))

On `OriginConsumer` and `Client`, rename `request_broadcast(path)` to `request(path)` and `announced_broadcast(path)` to `follow(path)`; `moq.AnnouncedBroadcast` is `moq.Following`.
Both take a keyword-only `identity=` (a `moq.Identity`) to refuse every other stream.
`request` resolves one stream: it retries as the routes covering the path change, and fails with an unroutable error only once discovery has synced with no covering route. `follow` hands out each stream that serves the path in turn.

### Announcements are a listing of present and absent paths

`AnnounceConsumer` yields `moq.AnnounceEvent` instead of `AnnounceUpdate`: `AnnounceEventPresent` where `update.active` was true and `AnnounceEventAbsent` where it was false, each carrying a `moq.Announce` as `announce`, with `prefix` and `route` (a `moq.RouteInfo`), or `AnnounceEventUnknown` for an event this version cannot name, which you skip. `captures` is gone: derive it from `prefix`.

`announced(prefix, *, filter=...)` loses `filter`: the prefix scopes the listing. A prefix with a leading, trailing, or doubled `/`, or any `*`, raises `Error.InvalidPrefix`, so `"live/"` becomes `"live"`, and a prefix outside the session's scope raises `Error.Unauthorized` instead of listing nothing. Another stream taking a path over keeps it present and is not listed, nor is a route's cost changing: hold `follow(path)` to see each stream in turn.

### `Following.available()` returns `None` once the path goes offline

`await following.available()` (or `await following`) returns `BroadcastConsumer | None`.
The first call returns the broadcast serving the path and never returns `None`. Each later call waits for the next stream to take the path over, or returns `None` when the path goes offline, or, when following an `identity`, when another stream takes it over.
Stop reading the previous broadcast on `None` and call `available()` again. A caller that only awaits the first broadcast can assert it is not `None`.

### A client asks only about what it watches ([#6165](https://github.com/moq-dev/moq/pull/6165))

On moq-lite, a client session asks its relay for announcements only under paths something watches, through `announced()`, `request()`, or `follow()`, instead of under its whole scope at connect.
`OriginConsumer.request()` owns the discovery of its path, so it finds a broadcast the relay serves with nothing else watching first; no announcement stream is needed beside it.
moq-transport and moq-lite-03/04 sessions are unchanged.

### Paths with an empty segment are refused ([#6648](https://github.com/moq-dev/moq/pull/6648))

Publishing, serving, or requesting a broadcast at a path with a leading, trailing, or doubled `/` raises instead of collapsing it. Pass the canonical path, such as `room/cam`.

### Broadcast `finish` is removed

`BroadcastProducer.finish()`, a deprecated alias for `close()`, is removed.
Call `BroadcastProducer.close()` where you called `finish()`.
To end the content first, call `moq.media.CatalogProducer.finish()`; the broadcast stays up until `close()`.

### Timestamps are exact ([#6946](https://github.com/moq-dev/moq/pull/6946), [#8638](https://github.com/moq-dev/moq/pull/8638))

Every `timestamp_us` is a `moq.Timestamp(value, scale)`: `Frame`, `Datagram`, `media.MediaFrame`, `audio.Frame`, `video.Frame`, and `video.DecodedFrame.timestamp()`. Build one with `moq.Timestamp.from_timedelta(d)` or `Timestamp(value=t, scale=1_000_000)` for `timestamp_us=t`, and read it with `to_timedelta()`. `scale` is `None` on an untimed track, where `value` is the group key: write `moq.Timestamp.unscaled(key)` there.
`write_frame(payload, timestamp_us=0)` on `TrackProducer` and `GroupProducer`, and the media `write_frame`, take a required `timestamp`.
A raw track you publish is untimed by default: pass `TrackInfo(timescale=1_000_000)` to keep 0.5's microsecond default.
`moq.media.CatalogProducer.now()` samples the broadcast clock for local-event stamps.

### Timestamps stop at 2^61 - 1 ([#6168](https://github.com/moq-dev/moq/pull/6168))

A `moq.Timestamp` whose `value` passes `2^61 - 1` raises `TimeOverflow`, the most moq-lite-05/06 can carry.
A received timestamp past it fails the group as a malformed track.
Clamp timestamps you build from unbounded input to `2^61 - 1`.

### Groups are created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848), [#9961](https://github.com/moq-dev/moq/pull/9961))

`TrackProducer.append_group()` is `append_group(payload, timestamp)`, taking the group's first frame. `TrackProducer.create_group(sequence)`, for a group below the newest, moved to the track's requests handle as `track.requests().create_group(payload, timestamp)`, beside `skip_groups(start, end)` and `drop_groups(start, end)`. A group is keyed by its first frame's timestamp, which `GroupProducer.start` and `GroupConsumer.start` return (was `sequence`); on an untimed track pass `moq.Timestamp.unscaled(key)`, choosing a key past the newest group. The same rename applies to `media.GroupConsumer.start`, `fetch_group(name, start)`, and `TrackProducer.finish_at(final_start)`. A start at or before a group the track holds raises `TimestampMismatch`.
A group skipped in a track you write out of order is no longer given up after a second: declare it with `skip_groups` or `finish_at`, or serve it from a fill.

```python
group = track.append_group(payload, timestamp)
group.write_frame(next_payload, next_timestamp)
group.finish()
```

### A timed track refuses a group that rewinds ([#5803](https://github.com/moq-dev/moq/pull/5803))

`write_frame`, `append_group`, and `create_group` raise `TimestampMismatch` when a group's first frame starts before a lower group's, or after a higher one's, or when a frame is stamped below the frame before it in its group.
A publisher whose timeline restarts publishes a new broadcast instead.

### `GroupProducer.abort` takes no code ([#10112](https://github.com/moq-dev/moq/pull/10112))

`GroupProducer.abort(error_code)` is `abort()`: its readers end with a `Protocol` error of kind `CANCEL`, and a reader still owed the group asks the track's requests for it again. Call the new `skip()` instead for a group that will never exist.

### `TrackProducer.abort` is `close` ([#10616](https://github.com/moq-dev/moq/pull/10616))

`TrackProducer.abort(error_code)` is removed. Call `close()` to release the track without finishing it: a track nobody wants ends cleanly, and a reader that still wants it reads `Dropped`. Nothing carries an error code to a track's readers any more; to refuse a track with a code, call `TrackRequest.reject(code)` before accepting it.

### Releasing a track producer ends it cleanly ([#9550](https://github.com/moq-dev/moq/pull/9550))

Dropping every reference to a `TrackProducer` while nobody wants the track ends it cleanly at its live edge instead of aborting it with `Dropped`. While a reader still wants it, the broadcast's request handler is asked for the track again when one is live; otherwise the reader reads `Dropped`.

### Readers read past a failed group ([#9847](https://github.com/moq-dev/moq/pull/9847), [#9529](https://github.com/moq-dev/moq/pull/9529))

`TrackConsumer.read_frame` and the `moq.json` snapshot and window consumers read past a group that failed for any reason, a publisher's group abort included, where they used to end the track with that error.
A reader holding several groups, such as a backlog or a replayed cache, now gets them in the subscription's group order, newest first by default: pass `moq.Range(order=moq.Order.ASCENDING)` to keep oldest first.

### Finished tracks stay until the broadcast ends ([#6157](https://github.com/moq-dev/moq/pull/6157))

A finished track now stays listed, with its catalog rendition and demand, until its broadcast closes.
Publish a replacement under a new name, and expect a finished track's demand watch to end with the broadcast.

### `TrackInfo.max_age` defaults to zero ([#7729](https://github.com/moq-dev/moq/pull/7729))

`TrackInfo.max_age_us` is `max_age: timedelta | None`, defaulting to `timedelta(0)`: a bare `TrackInfo()` and an omitted one advertise a zero max age, serving only the live edge, where 0.5 kept 5 s. `None` means no publisher limit. Pass `max_age=timedelta(seconds=5)` to keep the old default.

### Priorities are signed ([#6142](https://github.com/moq-dev/moq/pull/6142))

`TrackInfo.priority`, the subscription priority (now `Range.priority`), and `FetchGroupOptions.priority` take `-128..=127`, higher first, and 0 is the unset midpoint.
`TrackInfo.priority` defaulted to 127 and now defaults to 0.
To keep a value's moq-lite byte, subtract 128 from it: 255 becomes 127, 128 becomes 0, and 0 becomes -128.

### Subscriptions take a delay and ranges ([#5732](https://github.com/moq-dev/moq/pull/5732), [#7077](https://github.com/moq-dev/moq/pull/7077), [#7403](https://github.com/moq-dev/moq/pull/7403), [#7697](https://github.com/moq-dev/moq/pull/7697), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719))

`Subscription(priority, max_age_us, group_start, group_end)` is `Subscription(delay=Delay(), ranges=None)`:

- `delay` is a `moq.Delay(min=None, max=timedelta(0))`. `max` replaces `max_age_us`: how late a non-latest group may fall before it is skipped, `None` for no subscriber limit. A bare `Subscription()` keeps 0.5's zero. `min` is the target latency: a range with no start joins live that far behind the edge, and `None` reaches back as far as `max` allows.
- `ranges` is `None` for one range with no start, or a list of `moq.Range(start=None, end=None, priority=0, order=None)` whose ends are `moq.Timestamp`s, unscaled in the track's timescale (a scaled one raises `TimestampMismatch`): `group_start` and `group_end` named sequence numbers, and a range names each group by its start instead: `group_start=g` is `Range(start=moq.Timestamp.unscaled(first))`, `first` the first wanted group's start, and the exclusive `group_end=e` is the inclusive `end=moq.Timestamp.unscaled(last)`, `last` the last wanted group's start, or `ranges=[]` when `e` is 0. A range with a start is a history floor whose groups never go stale, unlike a live join's `max`: to keep a live subscription's age budget above a floor, leave the range's start unset, so `delay` places it, keep any `end`, and skip groups below the floor in your read loop. A count of groups back has no replacement.
- `priority` moves onto each `Range`, signed (see "Priorities are signed").

A subscription reads only the groups its own ranges cover. `TrackConsumer.update` raises on a time an untimed track can't serve.

### Track demand reports whether it is wanted ([#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))

`TrackDemand.is_used()`, `used()`, and `unused()` are gone, as are `name()`, `used()`, and `unused()` on `TrackProducer`. `wanted()` returns whether anyone subscribes, and `await wanted_changed()` waits for it to change (the first call returns at once): loop until it returns `True` where you awaited `used()`, and `False` where you awaited `unused()`. `await demand.refresh()` waits for a subscriber asking for a new group, configured by `TrackInfo(refresh=moq.TrackRefresh(ratio, interval))`.

### Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))

`BroadcastProducer.dynamic()`, `TrackProducer.dynamic()`, and `TrackRequest.dynamic()` are `requests()`, returning `BroadcastRequests` and `TrackRequests` (were `BroadcastDynamic` and `TrackDynamic`). `await requested_track()` returns `None` at the end instead of raising. `TrackRequest.abort(code)` is `reject(code)`. `OriginProducer.dynamic` is `claim` (see "Publishing goes through one `Route` handle"), and a track's handler serves fills (see "Track requests hand out fills").

### Track requests hand out fills ([#6171](https://github.com/moq-dev/moq/pull/6171), [#8915](https://github.com/moq-dev/moq/pull/8915))

`TrackDynamic` is `TrackRequests` (from `TrackProducer.requests()` or `TrackRequest.requests()`), and `await requested_group()` returning a `GroupRequest` is `await requested_fill()` returning `Fill | None`, `None` once the track ends; `async for` iterates it. A fill names a run of groups readers miss: `start` (a `moq.Position` with `group` and `frame`), the exclusive `end`, `priority`, and `order`.

- `GroupRequest.sequence` is the key you pass to `Fill.accept(start)`, which returns the `GroupProducer`; on a timed track, frame 0 must be stamped at `start`.
- `GroupRequest.abort(code)` for a missing group is `Fill.drop_groups(start, end)`.
- Serve a fill by looping on `await wanted_changed()` until it returns `None`, accepting one group per call: it returns the next group only once every group the fill accepted reached a reader, so the handler writes at its fastest reader's pace. `wanted()` returns at once. Serve the fills you take in their own tasks, since each waits on its own readers.

### `GroupProducer.ready` paces a writer

`await GroupProducer.ready(size)` is new: it waits until a frame of `size` bytes fits a window ahead of the fastest reader. Await it before each `write_frame` so the writer waits for its fastest reader instead of evicting it, though not for slower readers. Existing writers are unchanged.

### Separate datagram tracks ([#9965](https://github.com/moq-dev/moq/pull/9965))

`TrackProducer.append_datagram(payload, timestamp_us)` and `TrackConsumer.recv_datagram()` are removed. Create a datagram track with `broadcast.create_datagrams(name, info)` and read one with `consumer.datagrams(name)`. Write with `DatagramProducer.write(payload, timestamp)`, which returns nothing: a datagram has no sequence and is keyed by its `moq.Timestamp`, so make each one unique per track. `moq.Datagram` is `(timestamp, payload)`. `DatagramConsumer` supports `await recv()` and `async for`. `DatagramInfo` holds only `priority` and an optional `timescale`. Demand is `priority()` / `await priority_changed(last)`; on-demand handlers come from `broadcast.requests().datagrams()`. Stream and datagram tracks of the same name are independent.

### Tracks received over moq-lite-05/06 are untimed ([#9954](https://github.com/moq-dev/moq/pull/9954))

A raw or datagram track received over moq-lite-05/06 arrives untimed: `TrackConsumer.info().timescale` is `None`, and each `Frame` and `Datagram` carries `moq.Timestamp.unscaled(key)` (its group key, or a datagram's sequence) instead of the publisher's timestamp. Default sessions negotiate moq-lite-07, so this covers only a hop pinned to or falling back to moq-lite-05/06. Media in the Legacy, LOC, or CMAF containers carries its own time and is unaffected.

### JSON data tracks wrap a track ([#4519](https://github.com/moq-dev/moq/pull/4519))

`BroadcastProducer.publish_json_snapshot` / `publish_json_stream` and the matching consumers are gone.
Create the track with `broadcast.publish_track(name, info)`, then wrap it: `moq.json.SnapshotProducer(broadcast, track, *, deltas=True)` and `moq.json.StreamProducer(broadcast, track)`. Read with `moq.json.SnapshotConsumer(broadcast, name)` and `moq.json.StreamConsumer(await broadcast.subscribe_track(name))`. Opaque bytes go on the `TrackProducer` directly. The producers raise `Error.Codec` for a track from another broadcast or one already finished.

```python
track = broadcast.publish_track("state", moq.TrackInfo(timescale=1_000))
state = moq.json.SnapshotProducer(broadcast, track)
```

### Compression moves to the track

The `compression=` keyword of `publish_json_snapshot`, `publish_json_stream`, `subscribe_json_snapshot`, and `subscribe_json_stream` is gone with them (see "JSON data tracks wrap a track"): publish the track with `TrackInfo(compression=moq.Compression.deflate())` instead; a consumer reads a compressed track with no option of its own.

### JSON consumers yield `json.Timed` ([#5677](https://github.com/moq-dev/moq/pull/5677))

`json.SnapshotConsumer` and `json.StreamConsumer` yield `Timed(value, timestamp)` instead of the bare value; `timestamp` is a `moq.Timestamp`.
Iterating a snapshot consumer now yields each state in order, skipping every group a newer one supersedes; `await consumer.latest()` returns the newest.

### Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))

`await broadcast.subscribe_json_snapshot(name)` is `moq.json.SnapshotConsumer(broadcast, name, *, priority=0, delay=timedelta(0))`, which subscribes to the track itself; a refused subscription raises from the first read. Iteration skips every group a newer one supersedes, and `latest()` no longer waits for a lower group the track still owes. Publish a stream track when every state must survive, or a window track for a bounded recent history.

### JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))

`json.SnapshotProducer.update(value, timestamp)` and `json.StreamProducer.append(value, timestamp)`, like the new `json.WindowProducer.push` / `pop`, require a `Timestamp` on the broadcast clock, where 0.5 took none. Read it with `media.CatalogProducer(broadcast).now()`. Their track needs a timescale, such as `TrackInfo(timescale=1_000)`; one without is refused.

### JSON snapshot `delta_ratio` is `deltas`

`publish_json_snapshot(name, delta_ratio=...)` is replaced by `moq.json.SnapshotProducer(..., deltas=True)`.
Pass `deltas=False` where you passed `delta_ratio=0`, and drop the argument otherwise.
Publish the track with `TrackInfo(refresh=moq.TrackRefresh(ratio=8))`, which matches the old default, so a joiner gets the value restated in a fresh group.

### Media lives in `moq.media`

`BroadcastProducer.publish_audio`, `publish_video`, `publish_container`, their `_on_track` and `_stream` variants, `set_video_properties`, and `set_catalog_section`, and the consumer's catalog and media subscriptions, are gone.
Use `moq.media.TrackProducer.audio` / `video`, `ContainerProducer`, `CatalogProducer`, `CatalogConsumer`, `TrackConsumer`, and `GroupConsumer`.
Producers drop `name`, `used`, and `unused`; read them through `demand()`.

```python
audio = moq.media.TrackProducer.audio(broadcast, moq.media.AudioInit(format=moq.media.AudioFormat.opus(), data=opus_head))
```

`broadcast.subscribe_catalog()` and `broadcast.catalog()` are `await moq.media.CatalogConsumer.subscribe(broadcast, delay=timedelta(0))` and `await moq.media.catalog(broadcast)`. `set_catalog_section` / `remove_catalog_section` are `moq.media.CatalogProducer(broadcast).set_section` / `remove_section`. `MediaProducer.flush(timestamp_us)` and `seek(sequence)` are gone: write the next frame at its timestamp. `moq.media.Catalog` gains `timestamp`.

### Media track names belong to the target

Audio and video init records no longer carry a track name. Pass that name on the media producer's named target instead; init records describe only the codec and media.
`publish_audio(..., track=)` and `publish_video(..., track=)` are `moq.media.TrackProducer.audio(broadcast, init, target=moq.media.Named(name))` and `.video(...)`.

### Container byte streams use `moq.media.ContainerProducer` ([#5919](https://github.com/moq-dev/moq/pull/5919))

`BroadcastProducer.publish_container_stream(format)` and `publish_container(format, init)` have no separate importer: a container recovers its own framing, so `moq.media.ContainerProducer` takes chunks split anywhere.
Pass empty `data` and write the stream through it.
`ContainerInit`'s optional `timebase` shares one source's offset across container imports.

```python
stream = moq.media.ContainerProducer(broadcast, moq.media.ContainerInit(moq.media.ContainerFormat.fmp4(), b""))
```

### `ContainerFormat.fmp4()` unwraps to Legacy ([#6250](https://github.com/moq-dev/moq/pull/6250))

A container import with `moq.media.ContainerFormat.fmp4()` now publishes one Legacy frame per sample instead of one CMAF frame per fragment. The Python package has no CMAF passthrough; republish CMAF with `moq import fmp4 --cmaf`.

### Format selectors are objects ([#9359](https://github.com/moq-dev/moq/pull/9359), [#9129](https://github.com/moq-dev/moq/pull/9129), [#10689](https://github.com/moq-dev/moq/pull/10689))

`media.AudioFormat`, `media.VideoFormat`, `media.ContainerFormat`, `audio.SampleFormat`, `video.Codec`, and `video.PixelFormat` are objects built from class methods and compared with `==` or `name()`: `AudioFormat.OPUS` is `AudioFormat.opus()`, `ContainerFormat.FMP4` is `ContainerFormat.fmp4()`, `AudioSampleFormat.F32` is `audio.SampleFormat.f32()`, `VideoPixelFormat.RGBA` is `video.PixelFormat.rgba()`. The Annex B video formats are `VideoFormat.h264()` and `h265()` (were `AVC3` and `HEV1`). `media.Container` gains `RAW`, `CTS`, and `UNKNOWN` ([#9553](https://github.com/moq-dev/moq/pull/9553)): skip an `UNKNOWN` rendition, which raises `UnsupportedConfig` on subscribe.

### Media subscribe and fetch take a catalog rendition ([#5834](https://github.com/moq-dev/moq/pull/5834))

`await broadcast.subscribe_media(name, track, subscription)` and `await broadcast.fetch_media_group(name, sequence, track, options)` are `await moq.media.TrackConsumer.subscribe(broadcast, id, rendition, *, subscription=None)` and `await moq.media.GroupConsumer.fetch(broadcast, id, rendition, start, *, options=None)`, taking the catalog ID and its `Video` or `Audio` instead of a track name and container, and following the rendition's broadcast and track.

### `resolve` takes a catalog rendition ([#9807](https://github.com/moq-dev/moq/pull/9807))

`BroadcastConsumer.resolve(reference)` is `resolve(id, rendition)`, taking the catalog rendition the reference belongs to and reading its `broadcast` from it.

### A broadcast reference waits for its sibling's announcement ([#6254](https://github.com/moq-dev/moq/pull/6254))

Resolving a rendition's `broadcast` reference, through `BroadcastConsumer.resolve(id, rendition)` and the rendition-based subscribes and fetches, now waits for a sibling nothing announces yet instead of failing as unroutable, so a late sibling plays once it is announced.
Where you skipped such a rendition on that error, bound the call yourself: cancel the task or wrap it in `asyncio.wait_for`.

### `stalled` is `enabled` ([#4915](https://github.com/moq-dev/moq/pull/4915))

`moq.Video.stalled` (now `moq.media.Video`) is `enabled`, defaulting to `True` with the meaning inverted, and `moq.media.Audio` gains `enabled`.

### Video rendition preference

`moq.media.Video` (0.5's `moq.Video`) gains `preference`, defaulting to `0`. Prefer keyword construction. Higher values are preferred; compatibility transcodes use `-1`.

### Catalog renditions carry their warmup ([#7864](https://github.com/moq-dev/moq/pull/7864))

`moq.media.Audio` gains `warmup`, the catalog's decoder warmup; it defaults to `None` as the last field, so existing code keeps working. `moq.media.TrackConsumer` and `moq.audio.Consumer` read it from the rendition and start that much earlier.

### Native codecs have `audio` and `video` modules ([#5694](https://github.com/moq-dev/moq/pull/5694), [#10689](https://github.com/moq-dev/moq/pull/10689))

`broadcast.encode_audio(name, input, output)` is `moq.audio.Producer(catalog, input, output, *, track=name, bandwidth=None)`, and `broadcast.encode_video(input, output)` is `await moq.video.Producer.open(catalog, input, output, *, track=None, bandwidth=None, lower=None)`, where `catalog` is `moq.media.CatalogProducer(broadcast)`. Await each `video.Producer` call (`write`, `cut`, `set_bitrate`, `finish`) before the next; a call made while one is in flight raises `Error.Busy`.
`broadcast.decode_audio(name, catalog_audio, output)` / `decode_video(...)` are `await moq.audio.Consumer.subscribe(broadcast, id, rendition, output)` / `await moq.video.Consumer.subscribe(broadcast, id, rendition, output=None)`.
The producers' `name()`, `used()`, and `unused()` are gone: read subscriber state through `demand()`. `reset_epoch()` is `reanchor()`.
`VideoEncoderOutput.gop` (frames) is `join: timedelta | None`, the group duration: `gop=60` at 30 fps is `join=timedelta(seconds=2)`. `kind` is `backend` (`moq.video.Backend | None`), and `AUTO()` is gone: omit `backend` or pass `None`. `video.DecoderOutput` takes the same optional `backend=`.
`audio.Frame.timestamp` and `video.Frame.timestamp` are `moq.Timestamp`s instead of `timestamp_us`; `audio.EncoderOutput.frame_duration` is a `timedelta`.
`await moq.audio.Encoder.open(output)` and `await moq.video.Encoder.open(input, output)` encode without publishing; await their `encode`, `flush`, `set_bitrate`, and `finish`.

```python
catalog = moq.media.CatalogProducer(broadcast)
audio = moq.audio.Producer(
    catalog,
    moq.audio.EncoderInput(format=moq.audio.SampleFormat.f32(), sample_rate=48000, channels=1),
    moq.audio.EncoderOutput(codec=moq.audio.Codec.opus(), frame_duration=timedelta(milliseconds=20)),
    track="audio",
)
audio.write(moq.audio.Frame(timestamp=moq.Timestamp.from_timedelta(timedelta(0)), data=pcm))
```

### Exact encoder rates and publication options

Raw video input framerates are exact numerator/denominator records, not integers.
Use `video.FrameRate(numerator=30000, denominator=1001)` and move `track=` from `VideoEncoderOutput` (and `encode_audio`'s `name`) to `audio.Producer(..., track=)` / `video.Producer.open(..., track=)`.
The codec-only output records no longer contain track naming.

### Audio frame duration is optional

`audio.EncoderOutput.frame_duration` defaults to `None` for the codec's own frame. Pass `None` where you passed `frame_duration_us=0`.

### Decoder outputs take a `Delay` ([#7311](https://github.com/moq-dev/moq/pull/7311))

`AudioDecoderOutput.max_age_us` is `moq.audio.DecoderOutput.delay: Delay` plus `estimate: bool = True`, and `VideoDecoderOutput.max_age_us` is `moq.video.DecoderOutput.delay: Delay`; both default to `Delay()`, a zero max.
`Delay(min=..., max=...)`: `max` (`None` for no limit) is the old `max_age_us`, and `min` is the playout delay, where a cold join starts.
A fixed audio playout delay `d` is `delay=Delay(min=d, max=...)` with `estimate=False`.

### Decoders read gaps and ends

`AudioConsumer` is `moq.audio.Consumer` and yields `audio.Read` (`audio.Frame | audio.Gap | audio.End | audio.Unknown`); `VideoConsumer` is `moq.video.Consumer` and yields `video.Read` (`video.DecodedFrame | video.Gap | video.End | video.Unknown`); `MediaConsumer` is `moq.media.TrackConsumer` and yields `media.Read` (`media.MediaFrame | media.Gap | media.End | media.Unknown`). Check `isinstance(read, audio.Frame)` (or `video.DecodedFrame`, `media.MediaFrame`) where you used each item as a frame; a `Gap` marks lost media and an `End` where the publisher stopped its encoder, and what follows either does not continue what came before. Skip an `Unknown`, a kind of read this version cannot name.

### Decoded video frames are objects

`moq.VideoDecodedFrame` is `moq.video.DecodedFrame`, whose fields are methods: `timestamp()` (a `moq.Timestamp`), `width()`, `height()`, `pixels(format)`, and `surface()`. `close()` releases the picture to the decoder's pool before the object goes, after which `pixels` and `surface` raise `Error.Closed`. `VideoDecoderOutput.format` is gone; set `surface=True` to keep the decoder's native surface. Read `frame.pixels(moq.video.PixelFormat.rgba())` instead of `frame.data`.

### Media setup refusals are typed

Audio and video subscribe setup now reports `UnsupportedConfig` when the decoder refuses a codec, layout, or description, or when every video decoder for the codec reports that this device cannot decode the stream. Handle this variant to try another rendition instead of inspecting an audio/video error message or `Unsupported`. Decoder faults, such as a missing driver or no device, and later peer and decode failures keep their existing errors.

### `Allocator` ([#6751](https://github.com/moq-dev/moq/pull/6751), [#5845](https://github.com/moq-dev/moq/pull/5845))

`moq.Bandwidth` is `moq.Allocator`, `Session.bandwidth()` is `allocator()`, and `Reservation.grant()` is `rate()`. The producers' `bandwidth=` argument keeps its name.
`reserve(demand, max_bps)` takes the track's `demand()` instead of the producer.

### An idle reservation reads the share it would get ([#6781](https://github.com/moq-dev/moq/pull/6781))

`Reservation.rate()` reports the share the track would get back while nothing subscribes to it, instead of `None`; it still claims nothing from the other tracks. A sender that relied on `None` to hold its rate while unwatched should check the track's demand instead.

### Receive estimates come from `Session.recv_bandwidth` ([#5777](https://github.com/moq-dev/moq/pull/5777))

The connection stats no longer carry a receive estimate.
Hold the consumer `Session.recv_bandwidth` returns to request PROBE, read it with `rate()` or wait with `rate_changed()`, and drop it to stop.

```python
bandwidth = session.recv_bandwidth()
rate = bandwidth.rate() if bandwidth else None
```

### Errors ([#9920](https://github.com/moq-dev/moq/pull/9920), [#9970](https://github.com/moq-dev/moq/pull/9970), [#9969](https://github.com/moq-dev/moq/pull/9969))

`moq.Error` loses `Reject`, `InvalidRoute`, and `InvalidPattern`, and gains `Dropped`, `Expired`, `InvalidPrefix`, `InvalidIdentity`, `Config`, `UnsupportedCatalog`, `UnsupportedConfig`, and `OutOfRange`; `ProtocolKind` loses `KEY_VALUE_FORMATTING` and `SESSION_CLOSED` and gains `TOO_MANY_REQUESTS`, `EXPIRED`, `MALFORMED_AUTH_TOKEN`, `UNSUPPORTED`, `CONTROL_TIMEOUT`, `GROUP_TOO_LARGE`, and `SKIP`. A reader of a producer released unfinished gets `Dropped` where 0.5 gave `Internal`, and a track or group whose session closed raises `Closed` instead of `Protocol` with `SESSION_CLOSED` (`is_shutdown` covers it).
A received NOT\_FOUND or UNAUTHORIZED stream code raises `NotFound` or `Unauthorized` instead of `Protocol` with that kind. A cancelled stream raises `Protocol` with kind `CANCEL`, and `Cancelled` means only that you cancelled the object yourself. A clean session close, such as `cancel(0)` then `closed()`, raises `Closed` instead of `Cancelled`. A stream a peer resets with NOT\_SUPPORTED raises `Unsupported` instead of `Protocol`.
New: `moq.retry(err)` returns a `moq.Retry` (`SAME`, `REROUTE`, `NEVER`) saying whether to retry a failed call; prefer it, `is_auth`, and `is_shutdown` to matching variants.

### Error payloads are named `reason`

Errors that carried a positional string (`Transport`, `Internal`, `Connect`, ...) name it `reason`: read `err.reason` instead of `err[0]`.

### Background panics are reported ([#5562](https://github.com/moq-dev/moq/pull/5562))

A panic in a background task raises `moq.Error.Task` with the panic message as `reason`, and other objects keep running.

## 0.4 -> 0.5

### Publish split by kind

`publish_media*` is `publish_audio`, `publish_video`, or `publish_container`, each taking its own init.
For example, `publish_media("opus", opus_head)` is `publish_audio(moq.AudioFormat.OPUS, opus_head)`.
The raw encoder paths that used to be `publish_audio` / `publish_video` are `encode_audio` / `encode_video`.

### Renames

| Before | After |
| --- | --- |
| millisecond durations | microseconds (`max_age_us`, `Backoff.initial_us`) |
| `estimated_send_bitrate` / `estimated_recv_bitrate` | `estimated_send_rate` / `estimated_recv_rate` |
| `tls_disable_verify=True` | `tls_verify=False` |
| `Announced` / `Announcement` | `AnnounceConsumer` / `AnnounceUpdate` |
| `BroadcastRequest.abort` | `reject` |
| `OriginOptions` | `OriginConfig` |

### Errors are structured

`Error.Protocol` carries a `ProtocolError` (scope, wire code, kind) instead of a flattened message: read `e.details.kind` instead of parsing `str(e)`.
Setters raise (`Busy` during connect or listen) instead of dropping the value.
Track and group `finish()` keep the handle open, so a later `abort()` can still run.
