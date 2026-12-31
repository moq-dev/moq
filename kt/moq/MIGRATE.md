# Migrating the Kotlin dev.moq:moq package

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

### Track consumers split by read order

`TrackConsumer` now reads arrival-order groups with `recvGroup`. Start-order reads use the generated `OrderedTrackConsumer` selected with `subscribeTrackOrdered` or `consumeOrdered`; it provides `nextGroup` and `readFrame`.

TLS and WebSocket configuration now use typed variants. Use `ClientTrustSystem`, `ClientTrustRoots`, `ClientTrustFingerprints`, or `ClientTrustInsecure`, pair client credentials in `TlsKeyPair`, choose `ServerTlsFiles` or `ServerTlsGenerate`, and choose `WebSocketConfigEnabled` or `WebSocketConfigDisabled`. Empty selections fail during configuration.

`Server.listen(config)` now returns an already-bound server. Use `localAddr` immediately and
`certFingerprints()` without handling an error.

How to update your code for each breaking change, newest first.

## 0.5 -> 0.22

`dev.moq:moq` pins the matching `dev.moq:moq-ffi`, so upgrading the wrapper upgrades the bindings with it.

### Published on maven.moq.dev ([#9905](https://github.com/moq-dev/moq/pull/9905))

`dev.moq:moq` 0.22 publishes only to `https://maven.moq.dev`; 0.5.3 and earlier stay on Maven Central. Add the repository, scoped to the group:

```kotlin
repositories {
    exclusiveContent {
        forRepository { maven("https://maven.moq.dev") }
        filter { includeGroup("dev.moq") }
    }
    mavenCentral()
}
```

### Android requires API 26 ([#9908](https://github.com/moq-dev/moq/pull/9908))

The Android artifact requires Android 8.0 (API 26): raise the app's `minSdk` to 26, or stay on 0.5. The bindings no longer bundle `libc++_shared.so`; an app whose own native code links `c++_shared` packages it itself.

### Audio and video types live in their packages ([#5694](https://github.com/moq-dev/moq/pull/5694), [#9920](https://github.com/moq-dev/moq/pull/9920))

The root `AudioProducer`, `AudioConsumer`, `AudioFrame`, `AudioCodec`, `AudioSampleFormat`, `AudioEncoderInput`, `AudioEncoderOutput`, and `AudioDecoderOutput` typealiases are `dev.moq.audio.Producer`, `Consumer`, `Frame`, `Codec`, `SampleFormat`, `EncoderInput`, `EncoderOutput`, and `DecoderOutput`. The root `VideoProducer`, `VideoConsumer`, `VideoFrame`, `VideoCodec`, `VideoPixelFormat`, `VideoEncoderInput`, `VideoEncoderOutput`, `VideoEncoderKind`, `VideoDecoderOutput`, and `VideoDecodedFrame` are `dev.moq.video.Producer`, `Consumer`, `Frame`, `Codec`, `PixelFormat`, `EncoderInput`, `EncoderOutput`, `Backend`, `DecoderOutput`, and `DecodedFrame`. `JsonSnapshotProducer`, `JsonSnapshotConsumer`, `JsonStreamProducer`, `JsonStreamConsumer`, and `JsonSnapshotConfig` are `dev.moq.json.SnapshotProducer`, `SnapshotConsumer`, `StreamProducer`, `StreamConsumer`, and `SnapshotConfig`. `AnnouncedBroadcast`, `AnnounceUpdate`, `OriginDynamic`, `BroadcastDynamic`, `TrackDynamic`, `GroupRequest`, `Bandwidth`, and `ConnectionStatus` are `Following`, `AnnounceEvent`, `Claim`, `BroadcastRequests`, `TrackRequests`, `Fill`, `Allocator`, and `ConnectionState`.

### Flows follow their handles

`TrackConsumer.datagrams()` is `DatagramConsumer.datagrams()`, `BroadcastDynamic.requestedTracks()` is `BroadcastRequests.requestedTracks()`, `TrackDynamic.requestedGroups()` is `TrackRequests.requestedFills()`, `OriginDynamic.requestedBroadcasts()` is `Claim.requestedBroadcasts()`, `Moq.announcements()` / `OriginConsumer.announcements()` are `announced(config).updates()`, `BroadcastConsumer.catalog()` is `dev.moq.media.catalog(broadcast)`, and `JsonSnapshotConsumer.values()` / `JsonStreamConsumer.values()` emit `json.Value` instead of `String` (see "JSON consumers emit timestamps"). Each flow cancels its handle when collection ends.

### `connect` takes a `ClientConfig` ([#4519](https://github.com/moq-dev/moq/pull/4519), [#8954](https://github.com/moq-dev/moq/pull/8954), [#9920](https://github.com/moq-dev/moq/pull/9920), [#9970](https://github.com/moq-dev/moq/pull/9970))

`Moq.connect(url, tlsVerify, tlsRoots, ..., subscribe)` is `Moq.connect(url, ClientConfig(...))`: `tlsVerify = false` is `tls = ClientTls(insecure = true)`; `tlsRoots`, `tlsSystemRoots`, `tlsFingerprints`, `tlsCert`, and `tlsKey` are `ClientTls` fields; `maxStreams` is `quic = QuicConfig(maxStreams = ...)`; `websocketEnabled` and `websocketDelay` are `websocket = WebSocketConfig(enabled, delay)`; `reconnect = false` is `once = true`; `subscribe` is `consume`. A value the native side cannot use throws `MoqException.Config`, including a bad bind address. A zero `timeout`, `QuicConfig.idleTimeout`, `pingInterval`, or `maxStreams` is refused: use `timeoutUnlimited`, `idleTimeoutUnlimited`, or null. `QuicConfig(congestionControl = CongestionControl.bbr())` (or `cubic()`, `unlimited()`) picks the controller.

`Backoff(initialUs, multiplier, maxUs, timeoutUs)` is `Backoff(initial, multiplier, max, maxUnlimited, timeout)`, all optional `java.time.Duration`s where null takes the default. `max = Duration.ZERO` retries at once and `maxUnlimited = true` uncaps the delay. `timeout = Duration.ZERO` gives up at the first failure, and the default (null) now retries forever where 0.5 gave up after 10 s: pass `Duration.ofSeconds(10)` to keep that.

`Server.listen(bind, tlsCert, tlsKey, tlsGenerate, publish, subscribe)` is `Server.listen(ServerConfig(bind, tls = ServerTls(cert, key, generate), publish = ..., consume = ...))`. With neither origin set, each session gets its own origin instead of sharing one, and `Server.createBroadcast` is gone: create an `OriginProducer`, pass it as `publish` (and `consume` to share what sessions publish), and call `origin.route(...)`. A request takes its origins in `accept(publish, consume)`, where null inherits the server's origin. `reject(401)` and `reject(403)` no longer mean unauthorized: call `rejectUnauthorized()`; `reject(code)` takes an application code. `Moq.close()` and `Server.close()` release the native handles.

```kotlin
val moq = Moq.connect(url, ClientConfig(tls = ClientTls(insecure = true), consume = origin))
```

### Client defaults leave the idle timeout unset ([#10367](https://github.com/moq-dev/moq/pull/10367))

Each transport uses its own idle timeout while `QuicConfig.idleTimeout` is null. To display the defaults, read `quic` and `qmux` from `idleTimeoutDefaults()`; QMux covers WebSocket, TCP, TLS, and Unix sockets. Set `idleTimeout` only for a user override, which applies to both transports.

### Key logging is opt-in ([#5907](https://github.com/moq-dev/moq/pull/5907))

`SSLKEYLOGFILE` alone no longer writes TLS session secrets.
Set `QuicConfig.keylog` to `true` as well to capture them; without `SSLKEYLOGFILE` the client or server refuses to build.

### Connection state ([#9979](https://github.com/moq-dev/moq/pull/9979), [#8478](https://github.com/moq-dev/moq/pull/8478))

`Session.status()` (`ConnectionStatus`) and `Moq.epoch()` are `session.state()`, a `ConnectionState(revision, connects, phase)`, and `session.stateChanged(after)`, which suspends until a revision past `after`. `ConnectionPhase` is `ConnectionPhaseConnecting`, `ConnectionPhaseConnected(version)`, `ConnectionPhaseDisconnected`, `ConnectionPhaseMigrating(version)`, `ConnectionPhaseClosed`, or `ConnectionPhaseUnknown` for a phase this version cannot name; each named phase carries the last `failure`, and an exhaustive `when` needs every branch. `connects` is the old `epoch()`.
`Moq.connect` still returns once the first session is established, but the first dial is no longer retried: it throws the dial's error, or a relay's refusal of the credential, so retry `connect` yourself if the relay may not be up yet. An established session reconnects with `Backoff` as before.

### Shutdown drains

`session.shutdown()` still returns at once, but it now requests a draining close instead of cancelling.
Await the suspending `session.closed()` to wait for the drain and catch delivery failures.
`Moq.close()` now cancels at once; to drain a `Moq`, call `moq.shutdown()`, await `moq.session.closed()`, then close it.
`Moq.drain()` is removed: call `moq.shutdown()` and then await `moq.session.closed()` instead.

### `Transport` variants

`Transport` loses `IROH` and gains `WEB_TRANSPORT`, `UNKNOWN`, and `TLS`, so an exhaustive `when` needs the new branches: a WebTransport session reports `WEB_TRANSPORT`, so `QUIC` now means raw QUIC only, and a `tls://` stream reports `TLS`, not `TCP`.
Check for `WEB_TRANSPORT` wherever you checked for `QUIC`.

### Durations are `java.time.Duration`

`Durations.kt` is gone: the records carry `java.time.Duration` fields instead of `*Us` integers, so `backoff.initial`, `backoff.max`, `backoff.timeout`, `stats.rtt`, `info.maxAge`, and `output.frameDuration` read the field directly and return a `java.time.Duration` instead of a `kotlin.time.Duration`, and constructors take `initial =` instead of `initialUs =`. `Subscription.maxAge` and the decoder outputs' `maxAge` became `Delay`s (see those entries). The `timestamp` extensions became `Timestamp` fields (see "Timestamps are exact").
Convert with `toKotlinDuration()` and `toJavaDuration()` where you want `kotlin.time.Duration`.
`AudioEncoderOutput.frameDuration` is nullable: pass null where you passed `frameDurationUs = 0u` for the codec's own frame.
`TrackConsumer.info()` no longer throws.

### "Epoch" means only the publisher epoch ([#5146](https://github.com/moq-dev/moq/pull/5146))

`Moq.epoch()` is `moq.session.state().connects`, and `AudioProducer.resetEpoch()` is `dev.moq.audio.Producer.reanchor()`.

### Publishing goes through one `Route`

- `OriginProducer.createBroadcast(path)` and `Moq.createBroadcast(path)` are `route(path, RouteOptions())`, returning a `Route`; fill `route.broadcast()`. `Server.createBroadcast` is gone: see "`connect` takes a `ClientConfig`".
- `BroadcastProducer.announce(route)` and `unannounce()` are `Route.announce()` and `withdraw()`; re-price with `setCost(cost)`. A route is visible at once unless `RouteOptions(hidden = true)`: set it and call `announce()` after filling the catalog to keep the old create-then-announce order.
- `OriginProducer.dynamic(prefix, route)` and `OriginDynamic` are `claim(prefix, RouteOptions())` and `Claim`. `requestedBroadcast()` is `requested()`, returning null once the claim is retracted or the origin closes, and the `requestedBroadcasts()` flow is an extension on `Claim`; cancelling it while it waits retracts the claim. `update(route)` is gone: use `setCost`, `announce`, and `withdraw`.
- `BroadcastRequest.accept(broadcast)` is `route(options)`, returning a `Route` for the requested path (create it hidden to fill it first, then `announce()`), or `serve(consumer)` to answer with a `BroadcastConsumer` you already hold under the claim's identity. A routed job mints its own identity unless its options name one, so a remote reader that resolved the path through the claim is reset onto the job once it announces: read such a path with `follow`.
- `RouteOptions(hidden, cost, identity)` replaces the `Route` record you announced with: `hops` and `anonymous` are gone, and so is `cold`. `Route.identity()` and `Claim.identity()` report the stream's `Identity`, minted at creation and kept across `withdraw` and `announce`. Pass `RouteOptions(identity = StableIdentity(id, epoch))` only for a publisher that continues its group starts across restarts, raising `epoch` on each.

Hold the `Route` (or `Claim`) for as long as the broadcast should stay announced: closing or cancelling it retracts it, while `BroadcastProducer.end()` still ends both. A `BroadcastProducer` alone no longer keeps it announced.

The `Route` record that announcements report is `RouteInfo(cost, identity, available)`.

### A relaying origin sets `proxy` ([#10595](https://github.com/moq-dev/moq/pull/10595))

Sessions negotiate moq-lite-07 by default, which forwards only an origin's own claims. An application that relays between sessions through one origin creates it with `OriginProducer(OriginConfig(proxy = true))`.

### `request` and `follow` name the two resolutions ([#7193](https://github.com/moq-dev/moq/pull/7193), [#7489](https://github.com/moq-dev/moq/pull/7489))

On `OriginConsumer` and `Moq`, rename `requestBroadcast(path)` to `request(path)` and `announcedBroadcast(path)` to `follow(path)`; the `AnnouncedBroadcast` typealias is `Following`.
Both take an optional `identity: Identity?` to refuse every other stream.
`request` resolves one stream: it retries as the routes covering the path change, and fails with an unroutable error only once discovery has synced with no covering route. `follow` hands out each stream that serves the path in turn.

### Announcements are a listing

`Moq.announcements(config)` and `OriginConsumer.announcements(config)`, flows of `AnnounceUpdate`, are `announced(config).updates()`, a flow of `AnnounceEvent`: `AnnounceEventPresent` where `update.active()` was true and `AnnounceEventAbsent` where it was false, each carrying an `Announce` record as `announce`, with `prefix` and `route` (a `RouteInfo`), or `AnnounceEventUnknown` for an event this version cannot name, which you skip. `captures()` is gone: derive it from `prefix`.
`AnnounceConfig.filter` is removed: `prefix` scopes the listing. A prefix with a leading, trailing, or doubled `/`, or any `*`, throws `MoqException.InvalidPrefix`, so `"live/"` becomes `"live"`, and a prefix outside the session's scope throws `Unauthorized` instead of listing nothing. Another stream taking a path over keeps it present and is not reported, nor is a route's cost changing: hold `follow(path)`, whose `available()` returns each stream in turn.

```kotlin
val following = moq.follow("live/camera")
while (true) {
    val broadcast = following.available() ?: continue // offline until the next stream
    play(broadcast)
}
```

### `Following.available()` returns null once the path goes offline

`following.available()` returns `BroadcastConsumer?`.
The first call returns the broadcast serving the path and never returns null. Each later call waits for the next stream to take the path over, or returns null once the followed path goes offline, or, for a `follow(path, identity)` pinned to an identity, once another stream takes it over.
Drop what you read from the previous broadcast either way. A caller that only waits for the first broadcast can take it with `!!`.

### A client asks only about what it watches ([#6165](https://github.com/moq-dev/moq/pull/6165))

On moq-lite, a client session asks its relay for announcements only under paths something watches, through `announced()`, `request()`, or `follow()`, instead of under its whole scope at connect.
`request()` owns the discovery of its path, so it finds a broadcast the relay serves with nothing else watching first; no announcement stream is needed beside it.
moq-transport and moq-lite-03/04 sessions are unchanged.

### Paths with an empty segment are refused ([#6648](https://github.com/moq-dev/moq/pull/6648))

Publishing, serving, or requesting a broadcast at a path with a leading, trailing, or doubled `/` throws instead of collapsing it. Pass the canonical path, such as `room/cam`.

### Broadcast `finish` is removed

`BroadcastProducer.finish()`, a deprecated alias for `end()`, is removed.
Call `BroadcastProducer.end()` where you called `finish()`.
To end the content first, call `CatalogProducer.finish()`; the broadcast stays up until `end()`.

### Timestamps are exact ([#6946](https://github.com/moq-dev/moq/pull/6946), [#8638](https://github.com/moq-dev/moq/pull/8638))

Every `timestampUs: ULong` is a `Timestamp(value, scale)`, and the `timestamp` extension properties are gone: `Frame`, `Datagram`, `MediaFrame`, `dev.moq.audio.Frame`, `dev.moq.video.Frame`, and `dev.moq.video.DecodedFrame.timestamp()`. Build one with `duration.toTimestamp()` or `Timestamp(t, 1_000_000uL)` for `timestampUs = t`, and read it with `toDuration()`. `scale` is null on an untimed track, where `value` is the group key: write `Timestamp.unscaled(key)` there.
A raw track you publish is untimed by default: pass `TrackInfo(timescale = 1_000_000uL, ...)` to keep 0.5's microsecond default. `CatalogProducer.now()` samples the broadcast clock for local-event stamps.

### Timestamps stop at 2^61 - 1 ([#6168](https://github.com/moq-dev/moq/pull/6168))

A `Timestamp` whose `value` passes `2^61 - 1` throws `MoqException.TimeOverflow`, the most moq-lite-05/06 can carry.
A received timestamp past it fails the group as a malformed track.
Clamp timestamps you build from unbounded input to `2^61 - 1`.

### Groups are created from their first frame ([#9848](https://github.com/moq-dev/moq/pull/9848), [#9961](https://github.com/moq-dev/moq/pull/9961))

`TrackProducer.appendGroup()` is `appendGroup(frame)`, taking the group's first `Frame(payload, timestamp)`. `TrackProducer.createGroup(sequence)`, for a group below the newest, moved to the track's requests handle as `track.requests().createGroup(frame)`, beside `skipGroups(start, end)` and `dropGroups(start, end)`. A group is keyed by its first frame's timestamp, which `GroupProducer.start()` and `GroupConsumer.start()` return (was `sequence()`); on an untimed track pass `Timestamp.unscaled(key)`, choosing a key past the newest group. The same rename applies to `MediaGroupConsumer`, `fetchGroup(name, start)`, and `TrackProducer.finishAt(finalStart)`. A start at or before a group the track holds throws `TimestampMismatch`.
A group skipped in a track you write out of order is no longer given up after a second: declare it with `skipGroups` or `finishAt`, or serve it from a fill.

### A timed track refuses a group that rewinds ([#5803](https://github.com/moq-dev/moq/pull/5803))

`writeFrame`, `appendGroup`, and `createGroup` throw `TimestampMismatch` when a group's first frame starts before a lower group's, or after a higher one's, or when a frame is stamped below the frame before it in its group.
A publisher whose timeline restarts publishes a new broadcast instead.

### `GroupProducer.abort` takes no code ([#10112](https://github.com/moq-dev/moq/pull/10112))

`GroupProducer.abort(errorCode)` is `abort()`: its readers end with a `Protocol` exception of kind `CANCEL`, and a reader still owed the group asks the track's requests for it again. Call the new `skip()` instead for a group that will never exist.

### `TrackProducer.abort` is `end` ([#10616](https://github.com/moq-dev/moq/pull/10616))

`TrackProducer.abort(errorCode)` and `DatagramProducer.abort(errorCode)` are removed. Call `end()` to stop the track without finishing it, as `BroadcastProducer.end()` does for a broadcast (`close()` still only releases the handle): a track nobody wants ends cleanly, and a reader that still wants it reads `Dropped`. Nothing carries an error code to a track's readers any more; to refuse a track with a code, call `TrackRequest.reject(code)` before accepting it.

### Closing a track producer ends it cleanly ([#9550](https://github.com/moq-dev/moq/pull/9550))

Releasing the last handle to a `TrackProducer` while nobody wants the track ends it cleanly at its live edge instead of aborting it with `Dropped`. While a reader still wants it, the broadcast's request handler is asked for the track again when one is live; otherwise the reader reads `Dropped`.

### Readers read past a failed group ([#9847](https://github.com/moq-dev/moq/pull/9847), [#9529](https://github.com/moq-dev/moq/pull/9529))

`TrackConsumer.readFrame()` and the `dev.moq.json` snapshot and window consumers read past a group that failed for any reason, a publisher's group abort included, where they used to end the track with that error.
A reader holding several groups, such as a backlog or a replayed cache, now gets them in the subscription's group order, newest first by default: pass `Range(order = Order.ASCENDING)` to keep oldest first.

### Finished tracks stay until the broadcast ends ([#6157](https://github.com/moq-dev/moq/pull/6157))

A finished track now stays listed, with its catalog rendition and demand, until its broadcast ends.
Publish a replacement under a new name, and expect a finished track's demand watch to end with the broadcast.

### `TrackInfo.maxAge` is required ([#7729](https://github.com/moq-dev/moq/pull/7729))

`TrackInfo.maxAgeUs: ULong?` (null meant 5 s) is `maxAge: java.time.Duration?` with no default, so every `TrackInfo(...)` names it: null means no publisher limit, `Duration.ZERO` serves only the live edge, and `Duration.ofSeconds(5)` keeps 0.5's default. A null `TrackInfo` advertises a zero max age. A received track's `info()` reports null when its publisher advertised no limit.

### Priorities are signed ([#6142](https://github.com/moq-dev/moq/pull/6142))

`TrackInfo.priority`, the subscription priority (now `Range.priority`), and `FetchGroupOptions.priority` are `Byte`, higher first, and 0 is the unset midpoint; write `priority = 3` instead of `3u`.
`TrackInfo.priority` defaulted to 127 and now defaults to 0.
To keep a value's moq-lite byte, subtract 128 from it: 255 becomes 127, 128 becomes 0, and 0 becomes -128.

### Subscriptions take a delay and ranges ([#5732](https://github.com/moq-dev/moq/pull/5732), [#7077](https://github.com/moq-dev/moq/pull/7077), [#7403](https://github.com/moq-dev/moq/pull/7403), [#7697](https://github.com/moq-dev/moq/pull/7697), [#9265](https://github.com/moq-dev/moq/pull/9265), [#9719](https://github.com/moq-dev/moq/pull/9719))

`Subscription(priority, maxAgeUs, groupStart, groupEnd)` is `Subscription(delay, ranges = null)`, and `delay` has no default: write `Subscription(delay = Delay(min = null, max = maxAge))`, or start from `Subscription.default()` (a zero max) and `copy` it. `Delay.max` replaces `maxAgeUs`: how late a non-latest group may fall before it is skipped, null for no subscriber limit. `Delay.min` is the target latency: a range with no start joins live that far behind the edge, and null reaches back as far as `max` allows.
`ranges` is null for one range with no start, or a list of `Range(start, end, priority, order)` whose ends are `Timestamp?`, unscaled in the track's timescale (a scaled one throws `TimestampMismatch`): `groupStart` and `groupEnd` named sequence numbers, and a range names each group by its start instead: `groupStart = g` is `Range(start = Timestamp.unscaled(first), end = null)`, `first` the first wanted group's start, and the exclusive `groupEnd = e` is the inclusive `end = Timestamp.unscaled(last)`, `last` the last wanted group's start, or `ranges = emptyList()` when `e` is 0. A range with a start is a history floor whose groups never go stale, unlike a live join's `max`: to keep a live subscription's age budget above a floor, leave the range's start unset, so `delay` places it, keep any `end`, and skip groups below the floor in your read loop. A count of groups back has no replacement. `priority` moves onto each `Range`, as a `Byte` (see "Priorities are signed").
A subscription reads only the groups its own ranges cover. `TrackConsumer.update` throws on a time an untimed track can't serve.

### Track demand reports whether it is wanted ([#5930](https://github.com/moq-dev/moq/pull/5930), [#9054](https://github.com/moq-dev/moq/pull/9054))

`TrackDemand.isUsed()`, `used()`, and `unused()` are gone, as are `name()`, `used()`, and `unused()` on `TrackProducer`. `wanted()` returns whether anyone subscribes, and `wantedChanged()` suspends until it changes (the first call returns at once): loop until it returns true where you called `used()`, and false where you called `unused()`. `TrackInfo(refresh = n)` is `TrackInfo(refresh = TrackRefresh(ratio = n), ...)`, and `demand.refresh()` waits for a subscriber asking for a new group.

### Request handlers are `requests()` ([#6752](https://github.com/moq-dev/moq/pull/6752))

`dynamic()` on `BroadcastProducer`, `TrackProducer`, and `TrackRequest` is `requests()`, returning `BroadcastRequests` and `TrackRequests` (were `BroadcastDynamic` and `TrackDynamic`); the `requestedTracks()` flow moves with them. `requestedTrack()` returns null at the end instead of throwing. `TrackRequest.abort(code)` is `reject(code)`. `OriginProducer.dynamic` is `claim` (see "Publishing goes through one `Route`"), and a track's handler serves fills (see "Track requests hand out fills").

### Track requests hand out fills ([#6171](https://github.com/moq-dev/moq/pull/6171), [#8915](https://github.com/moq-dev/moq/pull/8915))

`TrackDynamic` is `TrackRequests` (from `TrackProducer.requests()` or `TrackRequest.requests()`), and `requestedGroup()` returning a `GroupRequest` is `requestedFill()` returning `Fill?`, null once the track ends; the `requestedGroups()` flow is `requestedFills()`. A fill names a run of groups readers miss: `start()` (a `Position` with `group` and `frame`), the exclusive `end()`, `priority()`, and `order()`; `priority()` and `order()` throw `MoqException.Cancelled` once you `cancel()` the fill.

- `GroupRequest.sequence()` is the key you pass to `Fill.accept(start)`, which returns the `GroupProducer`; on a timed track, frame 0 must be stamped at `start`.
- `GroupRequest.abort(code)` for a missing group is `Fill.dropGroups(start, end)`.
- Serve a fill by looping on `wantedChanged()` until it returns null, accepting one group per call: it returns the next group only once every group the fill accepted reached a reader, so the handler writes at its fastest reader's pace. `wanted()` returns at once. Serve the fills you take in their own coroutines, since each waits on its own readers.

### `GroupProducer.ready` paces a writer

`GroupProducer.ready(size)` is a new suspending call that waits until a frame of `size` bytes fits a window ahead of the fastest reader. Call it before each `writeFrame` so the writer waits for its fastest reader instead of evicting it, though not for slower readers. Existing writers are unchanged.

### Separate datagram tracks ([#9965](https://github.com/moq-dev/moq/pull/9965))

`TrackProducer.appendDatagram(frame)`, `TrackConsumer.recvDatagram()`, and the `TrackConsumer.datagrams()` flow are removed. Create a datagram track with `BroadcastProducer.createDatagrams(name, info)` and read one with `BroadcastConsumer.datagrams(name)`. `DatagramProducer.write(Datagram(timestamp, payload))` returns nothing: `Datagram` loses `sequence` and is keyed by its `Timestamp`, so make each one unique per track. `DatagramConsumer` has `recv()` and the `datagrams()` flow. Use `priority()` / `priorityChanged(last)` for aggregate demand, and `BroadcastRequests.datagrams()` / `DatagramRequests.requested()` for on-demand tracks. `DatagramInfo` has only `priority` and an optional `timescale`.

### Tracks received over moq-lite-05/06 are untimed ([#9954](https://github.com/moq-dev/moq/pull/9954))

A raw or datagram track received over moq-lite-05/06 arrives untimed: `TrackConsumer.info().timescale` is null, and each `Frame` and `Datagram` carries `Timestamp.unscaled(key)` (its group key, or a datagram's sequence) instead of the publisher's timestamp. Default sessions negotiate moq-lite-07, so this covers only a hop pinned to or falling back to moq-lite-05/06. Media in the Legacy, LOC, or CMAF containers carries its own time and is unaffected.

### Data tracks wrap a track

`BroadcastProducer.publishJsonSnapshot` / `publishJsonStream`, the binary variants, and the matching consumers are gone.
Create the track, then wrap it: `dev.moq.json.SnapshotProducer(broadcast, track, SnapshotConfig(deltas))`, `StreamProducer(broadcast, track)`, `SnapshotConsumer(broadcast, name, config)`, and `StreamConsumer(track)`. Opaque bytes, including what the binary producers wrote, go on the `TrackProducer` directly. The producers throw `MoqException.Codec` for a track from another broadcast or one already finished.

```kotlin
val track = broadcast.publishTrack("state", TrackInfo(maxAge = null, timescale = 1_000uL))
val state = dev.moq.json.SnapshotProducer(broadcast, track, dev.moq.json.SnapshotConfig())
```

### Compression moves to the track

`JsonSnapshotConfig.compression` and `JsonStreamConfig` are removed, as are the binary producers. Publish the track with `TrackInfo(compression = Compression.deflate(), ...)` instead; a consumer reads a compressed track with no option of its own.

### JSON consumers emit timestamps ([#5677](https://github.com/moq-dev/moq/pull/5677))

`values()` emits `json.Value` (`value`, plus `timestamp` as a `Timestamp`) instead of a string, and `valuesAs<T>()` emits `Timed<T>(value, timestamp: Timestamp)`.
A snapshot consumer's `next()` now yields each state in order, skipping every group a newer one supersedes; call `latest()` for the newest.

### Snapshot consumers subscribe themselves at a zero delay ([#7736](https://github.com/moq-dev/moq/pull/7736))

`subscribeJsonSnapshot(name, ...)` is `dev.moq.json.SnapshotConsumer(broadcast, name, config)`, where `config` is an optional `SnapshotConsumerConfig(priority, delay)` (null for priority 0 and a zero delay). It subscribes to the track itself; a refused subscription throws from the first read. `values()` skips every group a newer one supersedes, and `latest()` no longer waits for a lower group the track still owes. Publish a stream track when every state must survive, or a window track for a bounded recent history.

### JSON writes take a broadcast-clock timestamp ([#7691](https://github.com/moq-dev/moq/pull/7691))

`json.SnapshotProducer.update(value, timestamp)` and `json.StreamProducer.append(value, timestamp)`, like the new `json.WindowProducer.push` / `pop`, require a `Timestamp` on the broadcast clock where 0.5 took none, for both the typed and the `String` overloads. Read it with `media.CatalogProducer(broadcast).now()`. Their track needs a timescale, such as `TrackInfo(timescale = 1_000uL, ...)`; one without is refused.

### JSON snapshot `deltaRatio` is `deltas`

`JsonSnapshotConfig.deltaRatio: UInt` (now `dev.moq.json.SnapshotConfig`) is replaced by `deltas: Boolean` (default `true`).
Pass `deltas = false` where you passed `deltaRatio = 0u`, and drop the argument otherwise.
Publish the track with `TrackInfo(refresh = TrackRefresh(ratio = 8u), ...)`, which matches the old default, so a joiner gets the value restated in a fresh group.

### Media lives in `dev.moq.media`

`BroadcastProducer.publishAudio`, `publishVideo`, `publishContainer`, their `OnTrack` and `Stream` variants, `setVideoProperties`, and `setCatalogSection`, and the consumer's catalog and media subscriptions, are gone.
Use `TrackProducer.audio` / `video`, `ContainerProducer`, `CatalogProducer` (with `setSection`), `CatalogConsumer.subscribe`, `TrackConsumer.subscribe`, and `GroupConsumer.fetch`.
Producers drop `name`, `used`, and `unused`; read them through `demand()`.

```kotlin
val audio = dev.moq.media.TrackProducer.audio(broadcast, Named(null), AudioInit(format = AudioFormat.opus(), data = opusHead))
```

`BroadcastConsumer.catalog()` is `dev.moq.media.catalog(broadcast)`, and `subscribeCatalog()` is `CatalogConsumer.subscribe(broadcast, delay)`. `MediaProducer.flush(timestampUs)` and `seek(sequence)` are gone: write the next frame at its timestamp. `Catalog` gains `timestamp`. The root `MediaProducer`, `MediaStreamProducer`, `ContainerProducer`, `ContainerStreamProducer`, `MediaConsumer`, `MediaGroupConsumer`, `CatalogConsumer`, `Catalog`, `MediaFrame`, `Video`, `Audio`, `VideoHint`, `AudioFormat`, `VideoFormat`, `ContainerFormat`, `VideoProperties`, `AudioInit`, `VideoInit`, `ContainerInit`, and `Dimensions` typealiases are `dev.moq.media.TrackProducer`, `TrackStreamProducer`, `ContainerProducer` (both), `TrackConsumer`, `GroupConsumer`, and the same names for the rest.

### Media track names belong to the target

Audio and video init records no longer carry a track name. Pass that name on the media producer's named target instead; init records describe only the codec and media.
`publishAudio(init)` / `publishVideo(init)` with `init.track` are `dev.moq.media.TrackProducer.audio(broadcast, Named(name), init)` / `.video(...)`.

### Container byte streams use `ContainerProducer` ([#5919](https://github.com/moq-dev/moq/pull/5919))

`BroadcastProducer.publishContainerStream` has no separate importer: a container recovers its own framing, so `dev.moq.media.ContainerProducer` takes chunks split anywhere.
Pass empty `data` and write the stream through it.
`ContainerInit`'s optional `timebase` shares one source's offset across container imports.

```kotlin
val stream = ContainerProducer(broadcast, ContainerInit(ContainerFormat.fmp4(), byteArrayOf(), null))
```

### `ContainerFormat.fmp4()` unwraps to Legacy ([#6250](https://github.com/moq-dev/moq/pull/6250))

A container import with `ContainerFormat.fmp4()` now publishes one Legacy frame per sample instead of one CMAF frame per fragment. The Kotlin package has no CMAF passthrough; republish CMAF with `moq import fmp4 --cmaf`.

### Format selectors are objects ([#9359](https://github.com/moq-dev/moq/pull/9359), [#9129](https://github.com/moq-dev/moq/pull/9129), [#10689](https://github.com/moq-dev/moq/pull/10689))

`AudioFormat`, `VideoFormat`, `ContainerFormat`, `dev.moq.audio.SampleFormat`, `dev.moq.video.Codec`, and `dev.moq.video.PixelFormat` are objects built from companion functions and compared with `==` or `name()`: `AudioFormat.OPUS` is `AudioFormat.opus()`, `AudioSampleFormat.F32` is `dev.moq.audio.SampleFormat.f32()`, `VideoPixelFormat.RGBA` is `dev.moq.video.PixelFormat.rgba()`, `VideoCodec.H264` is `dev.moq.video.Codec.h264()`. The Annex B video formats are `VideoFormat.h264()` and `h265()` (were `AVC3` and `HEV1`). `Container` gains `Raw`, `Cts`, and `Unknown` ([#9553](https://github.com/moq-dev/moq/pull/9553)): add the branches to an exhaustive `when`, and skip an `Unknown` rendition.

### Media subscribe and fetch take a catalog rendition ([#5834](https://github.com/moq-dev/moq/pull/5834))

`BroadcastConsumer.subscribeMedia(name, container, subscription)` and `fetchMediaGroup(name, sequence, container, options)` are `dev.moq.media.TrackConsumer.subscribe(broadcast, TrackConfig(rendition, subscription))` and `GroupConsumer.fetch(broadcast, GroupConfig(rendition, start, options))`, taking a `VideoRendition(id, video)` or `AudioRendition(id, audio)` instead of a track name and container, and following its broadcast and track.

```kotlin
val config = TrackConfig(rendition = VideoRendition(id, video))
```

### `resolve` takes a catalog rendition ([#9807](https://github.com/moq-dev/moq/pull/9807))

`BroadcastConsumer.resolve(reference)` is `resolve(rendition)`, taking the catalog `Rendition` and reading its `broadcast` from it.

### A broadcast reference waits for its sibling's announcement ([#6254](https://github.com/moq-dev/moq/pull/6254))

Resolving a rendition's `broadcast` reference in the rendition-based subscribes and fetches now waits for a sibling nothing announces yet instead of failing as unroutable, so a late sibling plays once it is announced.
Where you skipped such a rendition on that error, bound the call yourself: cancel the coroutine or wrap it in `withTimeout`.

### `stalled` is `enabled` ([#4915](https://github.com/moq-dev/moq/pull/4915))

`Video.stalled` is `enabled`, defaulting to true with the meaning inverted, and `Audio` gains `enabled`.
Replace `!video.stalled` with `video.enabled`.

### Video rendition preference

`dev.moq.media.Video` gains `preference: Int`, defaulting to `0`. Update positional constructors. Higher values are preferred; compatibility transcodes use `-1`.

### Catalog renditions carry their warmup ([#7864](https://github.com/moq-dev/moq/pull/7864))

`Audio` gains `warmup`, the catalog's decoder warmup; it defaults to `null` as the last field, so existing code keeps working. `dev.moq.media.TrackConsumer` and `dev.moq.audio.Consumer` read it from the rendition and start that much earlier.

### Native codecs have `audio` and `video` packages ([#5694](https://github.com/moq-dev/moq/pull/5694), [#10689](https://github.com/moq-dev/moq/pull/10689))

`BroadcastProducer.encodeAudio` is `dev.moq.audio.Producer(catalog, ProducerOptions(input, output, track, bandwidth))`, and `encodeVideo` is the suspending `dev.moq.video.Producer.open(catalog, ProducerOptions(input, output, track, bandwidth, lower))`, where `catalog` is `dev.moq.media.CatalogProducer(broadcast)`. The video producer's `write`, `cut`, `setBitrate`, and `finish` suspend: finish each before the next (a call made while one is in flight throws `MoqException.Busy`).
`BroadcastConsumer.decodeAudio` / `decodeVideo` are `dev.moq.audio.Consumer.subscribe(broadcast, dev.moq.audio.TrackConfig(id, rendition, output))` / `dev.moq.video.Consumer.subscribe(broadcast, dev.moq.video.TrackConfig(id, rendition, output))`.
The producers' `name()`, `used()`, and `unused()` are gone: read subscriber state through `demand()`. `resetEpoch()` is `reanchor()`.
`VideoEncoderOutput.gop: UInt?` (frames) is `join: java.time.Duration?`, the group duration: `gop = 60u` at 30 fps is `join = Duration.ofSeconds(2)`. `kind: VideoEncoderKind` is `backend: dev.moq.video.Backend?`, and `hardwareEncoder`, `softwareEncoder`, and `namedEncoder(name)` are `dev.moq.video.hardwareBackend`, `softwareBackend`, and `namedBackend(name)`; `autoEncoder` is gone, so leave `backend` null. `dev.moq.video.DecoderOutput` takes the same optional `backend`.
`AudioEncoderOutput.bitrate` is a `ULong?`.
`dev.moq.audio.Encoder.open(output)` and `dev.moq.video.Encoder.open(input, output)`, both suspending, encode without publishing; their `encode`, `flush`, `setBitrate`, and `finish` suspend.

```kotlin
val catalog = dev.moq.media.CatalogProducer(broadcast)
val video = dev.moq.video.Producer.open(catalog, dev.moq.video.ProducerOptions(input = input, output = output))
val reads = dev.moq.video.Consumer.subscribe(consumer, dev.moq.video.TrackConfig(id, rendition, decoder)).reads()
```

### Exact encoder rates and publication options

Raw video input framerates are exact numerator/denominator records, not integers.
Use `dev.moq.video.FrameRate(30000u, 1001u)`, construct `dev.moq.audio.Producer(catalog, ProducerOptions(input, output, track, bandwidth))`, and call the suspending `dev.moq.video.Producer.open(catalog, ProducerOptions(input, output, track, bandwidth, lower))`.
The codec-only output records no longer contain track naming.

### Decoder outputs take a `Delay` ([#7311](https://github.com/moq-dev/moq/pull/7311))

`AudioDecoderOutput.maxAgeUs` is `dev.moq.audio.DecoderOutput.delay: Delay?` plus `estimate: Boolean = true`, and `VideoDecoderOutput.maxAgeUs` is `dev.moq.video.DecoderOutput.delay: Delay?`; a null `delay` is zero for both.
`Delay(min, max)`: `max` (null for no limit) is the old `maxAgeUs`, and `min` is the playout delay, where a cold join starts.
A fixed audio playout delay `d` is `delay = Delay(min = d, max = ...)` with `estimate = false`.

### Decoders read gaps and ends

`AudioConsumer.frames()`, `VideoConsumer.frames()`, and `MediaConsumer.frames()` are `reads()` on `dev.moq.audio.Consumer`, `dev.moq.video.Consumer`, and `dev.moq.media.TrackConsumer`, and their `next()` returns a `Read` instead of a frame. Take `(read as? ReadFrame)?.frame` where you used the frame (a `dev.moq.video.DecodedFrame` for video); `ReadGap` marks lost media and `ReadEnd` where the publisher stopped its encoder, and what follows either does not continue what came before. Skip a `ReadUnknown`, a kind of read this version cannot name, and give it a branch in an exhaustive `when`.

### Decoded video frames are objects

`VideoDecodedFrame` is `dev.moq.video.DecodedFrame`, a closeable handle with `timestamp()` (a `Timestamp`), `width()`, `height()`, `pixels(format)`, and `surface()`, which throw `MoqException.Closed` once it is closed. `VideoDecoderOutput.format` is gone; set `surface = true` to keep the decoder's native surface. Replace `frame.data` with `frame.use { it.pixels(dev.moq.video.PixelFormat.rgba()) }`.

### Media setup refusals are typed

Audio and video subscribe setup now reports `MoqException.UnsupportedConfig` when the decoder refuses a codec, layout, or description, or when every video decoder for the codec reports that this device cannot decode the stream. Handle this variant to try another rendition instead of inspecting an audio/video error message or `Unsupported`. Decoder faults, such as a missing driver or no device, and later peer and decode failures keep their existing errors.

### `Allocator` ([#6751](https://github.com/moq-dev/moq/pull/6751), [#5845](https://github.com/moq-dev/moq/pull/5845))

`Bandwidth` is `Allocator`, `Moq.bandwidth()` and `Session.bandwidth()` are `allocator()`, and `Reservation.grant()` is `rate()`. The producers' `bandwidth` option keeps its name.
`reserve(demand, maxBps)` takes the track's `demand()` instead of the producer, and no longer throws.

### An idle reservation reads the share it would get ([#6781](https://github.com/moq-dev/moq/pull/6781))

`Reservation.rate()` reports the share the track would get back while nothing subscribes to it, instead of null; it still claims nothing from the other tracks. A sender that relied on null to hold its rate while unwatched should check the track's demand instead.

### Receive estimates come from `Session.recvBandwidth` ([#5777](https://github.com/moq-dev/moq/pull/5777))

The connection stats no longer carry a receive estimate.
Hold the consumer `Session.recvBandwidth` returns to request PROBE, read it with `rate()` or wait with `rateChanged()`, and `cancel()` it to stop.
Replace `stats().estimatedRecvRateBps` with `moq.session.recvBandwidth()?.rate()`.

### Errors ([#9920](https://github.com/moq-dev/moq/pull/9920), [#9970](https://github.com/moq-dev/moq/pull/9970), [#9969](https://github.com/moq-dev/moq/pull/9969))

`MoqException` loses `Reject`, `InvalidRoute`, and `InvalidPattern`, and gains `Dropped`, `Expired`, `InvalidPrefix`, `InvalidIdentity`, `Config`, `UnsupportedCatalog`, `UnsupportedConfig`, and `OutOfRange`; `ProtocolKind` loses `KEY_VALUE_FORMATTING` and `SESSION_CLOSED` and gains `TOO_MANY_REQUESTS`, `EXPIRED`, `MALFORMED_AUTH_TOKEN`, `UNSUPPORTED`, `CONTROL_TIMEOUT`, `GROUP_TOO_LARGE`, and `SKIP`, so an exhaustive `when` needs updating. A reader of a producer released unfinished gets `Dropped` where 0.5 gave `Internal`, and a track or group whose session closed throws `Closed` instead of `Protocol` with `SESSION_CLOSED` (`isShutdown` covers it).
A received NOT\_FOUND or UNAUTHORIZED stream code throws `NotFound` or `Unauthorized` instead of `Protocol` with that kind. A cancelled stream throws `Protocol` with kind `CANCEL`, and `Cancelled` means only that you cancelled the handle yourself. A clean session close, such as `cancel(0u)` then `closed()`, throws `Closed` instead of `Cancelled`. A stream a peer resets with NOT\_SUPPORTED throws `Unsupported` instead of `Protocol`.
New: `MoqException.retry` returns a `Retry` (`SAME`, `REROUTE`, `NEVER`) saying whether to retry a failed call.

### Error payloads are named `reason`

Exceptions that carried a positional string (`Transport`, `Internal`, `Connect`, ...) name it `reason`.
Read `e.reason` instead of `e.v1`.

### Background panics are reported ([#5562](https://github.com/moq-dev/moq/pull/5562))

A panic in a background task throws `uniffi.moq.MoqException.Task` with the panic message as `reason`, and other objects keep running.

## 0.4 -> 0.5

### Durations are `kotlin.time.Duration`

Extension properties expose every microsecond field as a `Duration`: `Frame.timestamp`, `Subscription.maxAge`, `ConnectionStats.rtt`, `Backoff.initial`, and the rest.
Replace the millisecond fields, such as `backoff.initialMs`, with these properties.

### `connect` grows options

`Moq.connect` gains `reconnect`, `backoff`, `maxStreams`, and the WebSocket fallback settings as named arguments.
Pass the origin by name: `Moq.connect(url, publish = origin)`.

### Publish split by kind

`publishMedia*` is `publishAudio`, `publishVideo`, or `publishContainer`, each taking its own init.
The raw encoder paths that used to be `publishAudio` / `publishVideo` are `encodeAudio` / `encodeVideo`.
For example, `publishAudio(AudioInit(format = AudioFormat.OPUS, data = opusHead))`.

### Renames

| Before | After |
| --- | --- |
| `estimatedSendBitrate` / `estimatedRecvBitrate` | `estimatedSendRate` / `estimatedRecvRate` |
| `Announced` / `Announcement` | `AnnounceConsumer` / `AnnounceUpdate` |
| `BroadcastRequest.abort` | `reject` |
| `OriginOptions` | `OriginConfig` |

### Errors are structured

`MoqException.Protocol` carries a `ProtocolError` (scope, wire code, kind) instead of a flattened message.
Setters throw (`Busy` during connect or listen) instead of dropping the value.
Track and group `finish()` keep the handle open, so a later `abort()` can still run.
Read `e.details.kind` and `e.details.code` instead of `e.message`.
