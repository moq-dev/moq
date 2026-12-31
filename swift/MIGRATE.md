# Migrating the Swift Moq package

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
This supersedes the [earlier lifetime guarantee for finished media](https://github.com/moq-dev/moq/pull/6157).

### Track consumers split by read order

`TrackConsumer` now reads arrival-order groups with `recvGroup()` and `groups`. Use `subscribeTrackOrdered` or `consumeOrdered` for an `OrderedTrackConsumer` with `nextGroup()` and `readFrame()`.

TLS and WebSocket configuration now use typed enum cases. Use `ClientTrust.system`, `.roots`, `.fingerprints`, or `.insecure`, pair client credentials in `TlsKeyPair`, choose `ServerTls.files(certs:)` or `.generate(hostnames:)`, and choose `WebSocketConfig.enabled(delay:)` or `.disabled`. Empty selections fail during configuration.

### Server binds in `Server.listen`

Replace `try Server(...)` plus `await server.listen()` with
`try await Server.listen(...)`. Read `localAddr` and `certFingerprints()` synchronously.

### `.named(name: "openh264")` no longer decodes ([#14783](https://github.com/moq-dev/moq/pull/14783))

Set `Video.DecoderOutput`'s `backend` to `.software` or `.named(name: "kodecs-h264")` instead. `"openh264"` still names the software encoder.

## 0.5 -> 0.22

### Requires iOS 16

The package requires iOS 16, up from iOS 15, since decoded video surfaces resize on the GPU with `VTPixelTransferSession`. Raise your app's iOS deployment target to 16; the macOS floor stays 12.3.

### Configuration is passed at init

`Client` and `Server` take every setting as an initializer argument and throw `MoqError.Config` for a value the native side cannot use. The setters are gone.

| 0.5 | 0.22 |
| --- | --- |
| `Client()` then setters | `try Client(bind:versions:tokens:timeout:timeoutUnlimited:race:resolutionDelay:tls:quic:websocket:once:backoff:implementation:publish:consume:)`, every argument defaulted |
| `setTlsVerify(false)` | `tls: ClientTls(insecure: true)` |
| `setTlsRoots`, `setTlsSystemRoots`, `setTlsFingerprints`, `setTlsCert`, `setTlsKey` | `ClientTls(roots:systemRoots:fingerprints:cert:key:)` |
| `bind(_:)` | `bind:` |
| `setQuicMaxStreams(n)` | `quic: QuicConfig(maxStreams: n)` |
| `setWebsocketEnabled(b)`, `setWebsocketDelay(us)` | `websocket: WebSocketConfig(enabled: b, delay: seconds)` |
| `setPublish`, `setConsume` | `publish:`, `consume:` |
| `setReconnect(false)` | `once: true` |
| `setBackoff(b)` | `backoff: b` |
| `Server()` then `bind`, `setTlsCert`, `setTlsKey`, `generateTls(hostnames:)` | `try Server(bind:versions:tls: ServerTls(cert:key:generate:), quic:implementation:publish:consume:)` |
| `Server.setPublish`, `setConsume` | `Server(publish:consume:)` |
| `Request.setPublish`, `setConsume` | `request.accept(publish:consume:)`, where `nil` inherits the server's origin |

`Backoff` fields are `TimeInterval?` seconds: `initialUs`, `maxUs`, and `timeoutUs` are `initial`, `max`, and `timeout`, and `multiplier` is optional. A `nil` field keeps its default and zero means zero: `timeout: 0` gives up at the first failure, so where you passed `timeoutUs: 0` to retry forever, pass `timeout: nil`. `maxUnlimited: true` lifts the cap on the delay.

A zero `timeout`, `quic.idleTimeout`, or `quic.pingInterval` is refused; pass `timeoutUnlimited: true`, `QuicConfig(idleTimeoutUnlimited: true)`, or a `nil` `pingInterval` instead.

`SSLKEYLOGFILE` alone no longer writes TLS session secrets: set `QuicConfig(keylog: true)` as well, and without `SSLKEYLOGFILE` the client or server refuses to build.

moq-lite-07 is now the default version, and on it an origin forwards only the broadcasts published on it. A server that relays between its sessions through one origin, passing it as both `publish:` and `consume:`, must create it with `OriginProducer(proxy: true)`.

```swift
let client = try Client(tls: ClientTls(insecure: true), once: true)
```

### `connect` fails fast, and sessions report a state

`Client.connect(to:)` still resolves once the session is established, but the first dial is no longer retried: it throws the dial's error, or the relay's refusal of the credential, and an app started before its relay is reachable calls it again. A session counts as established once the peer accepts its credential (on moq-lite 03/04, which never answer, once it stays up 1 s). Backoff paces only redials of an established session.

- `Session.status()` and `ConnectionStatus` are `state()` and `stateChanged(after: state.revision)`, returning `ConnectionState` (`revision`, `connects`, `phase`). Match the phase's data: `.connecting(failure:)`, `.connected(version:)`, `.disconnected(failure:)`, `.migrating(version:failure:)`, `.closed(failure:)`, and `.unknown`, a phase this version cannot name yet.
- `Session.epoch()` is `state().connects`.
- `Session.shutdown()` still returns at once but now requests a draining close; `try await session.closed()` waits for it and throws delivery failures. `drain()` is gone: call `shutdown()`, then `try await session.closed()`. Call `cancel(code: 0)` to close at once, as `shutdown()` did.
- `Session.bandwidth()` is `allocator()` (see `Allocator` below).
- `ConnectionStats.rttUs` is `rtt: TimeInterval?`, and `estimatedRecvRateBps` is gone: hold the `BandwidthConsumer` that `Session.recvBandwidth()` returns (`nil` when the version has no PROBE), read `rate()` or wait with `rateChanged()`, and release it to stop probing.

### Errors

- Cases that carried a positional string take a `reason:` label: `.Transport(reason:)`, `.Internal(reason:)`, `.Connect(reason:)`, and so on.
- `.Reject` is gone (nothing produced it), `.InvalidRoute` is gone, and `.InvalidPattern` is `.InvalidPrefix(reason:)`.
- New cases for exhaustive switches: `.Dropped`, `.Expired`, `.InvalidPrefix`, `.InvalidIdentity`, `.Config`, `.UnsupportedCatalog`, `.UnsupportedConfig`, and `.OutOfRange`. Audio and video subscribe setup throw `.UnsupportedConfig` when no decoder accepts the rendition: try another rendition there. Audio and video errors that wrap a transport, container, or timestamp failure arrive as that failure (`.Protocol`, `.NotFound`, `.Closed`, `.TimeOverflow`, ...) instead of `.Audio` or `.Video`.
- `ProtocolKind` loses `.keyValueFormatting` (compare `code` instead) and `.sessionClosed` (a closed session reads as `MoqError.Closed`), and gains `.tooManyRequests`, `.expired`, `.malformedAuthToken`, `.unsupported`, `.controlTimeout`, `.groupTooLarge`, and `.skip`.
- `Transport` loses `.iroh` and gains `.webTransport` (`.quic` now means raw QUIC only), `.tls`, and `.unknown`.
- A panic in a background task throws `.Task(reason:)` with the panic message, and other objects keep running.
- `Request.reject(code:)` takes an application code only: 401 and 403 no longer mean unauthorized. Call `try await request.rejectUnauthorized()`.
- `.Cancelled` now means only that you cancelled that handle yourself. A cancelled stream, whether its publisher, the peer, or this side cancelled it (a group `abort()` included), reads as `.Protocol` with kind `.cancel`, and a cleanly closed session, `cancel(code: 0)` included, as `.Closed`. A NOT\_FOUND or UNAUTHORIZED code from the peer reads as `.NotFound` or `.Unauthorized` instead of `.Protocol`. A stream a peer resets with NOT\_SUPPORTED reads as `.Unsupported` instead of `.Protocol`.

### Publishing goes through a `Route` or a `Claim`

| 0.5 | 0.22 |
| --- | --- |
| `OriginProducer.createBroadcast(path:)` then `broadcast.announce(route:)` | `let route = try origin.route(path:hidden:cost:identity:)`, filling `route.broadcast` |
| `BroadcastProducer.announce(route:)` (re-price) / `unannounce()` | `Route.setCost(_:)` / `withdraw()`, and `announce()` to show it again |
| `OriginProducer.dynamic(prefix:route:)` / `OriginDynamic` | `origin.claim(prefix:hidden:cost:identity:)` / `Claim` |
| `OriginDynamic.requestedBroadcast()` (throws `Closed` at the end) | `Claim.requested()`, `nil` once the claim is retracted or the origin closes; or iterate the claim |
| `OriginDynamic.update(route:)` | `Claim.setCost(_:)` |
| `BroadcastRequest.accept(broadcast:)` | `request.route(hidden:cost:identity:)`, filling `route.broadcast`; or `request.serve(broadcast:)` with a `BroadcastConsumer` you hold |
| `Route` (the announced record) | `RouteInfo` (`cost`, `identity`, `available`); `hops` and `cold` are gone |

A routed job mints its own identity unless it names one, so a remote reader that resolved the path through the claim is reset onto the job once it announces: read such a path with `follow`. A route is visible at once unless created `hidden: true`; to keep the 0.5 create-then-announce order, create it hidden, fill the catalog, then call `announce()`. Hold the `Route` or `Claim` while it should stay announced: releasing or cancelling it retracts it, and a `BroadcastProducer` alone no longer keeps it announced. `BroadcastProducer.close()` still ends both.

Pass `identity: StableIdentity(id: camera, epoch: run)` to publish a stable stream, or omit it for a fresh one. Pass one only from a publisher that continues its group starts across restarts, raising `epoch` on each. `Route.identity` and `Claim.identity` report the `Identity` to pass when pinning a subscriber to that stream.

### Announcements are a listing

`announced(prefix:filter:hidden:)` is `announced(prefix:hidden:)`: the `filter` is gone. The prefix must be canonical and hold no `*` (`"live/"` is `"live"`), and a prefix outside the consumer's scope throws `Unauthorized` instead of listing nothing. Only routes at or beneath the prefix are listed; a route on a shorter prefix that covers it is not, so resolve such a path with `request(path:)`.

`AnnounceConsumer` yields `AnnounceEvent` instead of `AnnounceUpdate`: `.present(announce:)` when a path becomes present (`active == true`), `.absent(announce:)` when it goes, and `.unknown` for an event this version cannot name yet, which a `switch` needs a case for and skips. `Announce` carries `prefix` and `route: RouteInfo`; `captures` is gone, so derive it from `prefix`. A path whose route or publisher identity changes stays present and is not reported again; hold `follow(path:)` to see the broadcast change.

### `request` and `follow`

`OriginConsumer.requestBroadcast(path:)` is `request(path:identity:)`, `announcedBroadcast(path:)` is `follow(path:identity:)`, and `AnnouncedBroadcast` is `Following`. A non-`nil` `identity` refuses every other publisher stream. `request` retries as the routes covering the path change and fails as unroutable only once discovery has synced with no covering route. It owns the discovery of its path, so it needs no `announced()` stream beside it.

`Following.available()` returns `BroadcastConsumer?`: after the first call, it returns `nil` once the path goes offline (or, when pinned with `identity:`, once another stream takes it over), and the next call returns whatever serves the path next. The first call never returns `nil`. It no longer throws `Closed` on cancel.

```swift
let following = try session.consume.follow(path: "live/camera")
while true {
    guard let broadcast = try await following.available() else { continue } // offline until the next stream
    play(broadcast)
}
```

On moq-lite, a client session asks its relay for announcements only under paths something watches, through `announced()`, `request(path:)`, or `follow(path:)`, instead of its whole scope at connect.

Publishing, serving, or requesting a path with a leading, trailing, or doubled `/` throws instead of collapsing it.

### Timestamps are exact `Timestamp` records

Every `timestampUs: UInt64` is `timestamp: Timestamp`, a `{value, scale}` record: `Frame`, `Media.MediaFrame`, `Datagram`, `Audio.Frame`, `Video.Frame`, `Video.DecodedFrame.timestamp()`, `Json.Timed`, and `Media.CatalogProducer.now()`. Write `Timestamp(value: us, scale: 1_000_000)` where you passed microseconds; `Timestamp(_ duration: Duration)` and `.duration` convert (macOS 13 / iOS 16). A write at another scale is converted to the track's; a `value` past `2^61 - 1` throws `TimeOverflow`, as does a received one, which fails its group as malformed.

Timestamps are required on every write. A track whose `TrackInfo.timescale` is `nil`, now the default, is untimed: it carries `Timestamp.unscaled(key)` instead, the group's key, and reads return the same. Pass `TrackInfo(maxAge: 5, timescale: 1_000_000)` to keep 0.5's microsecond default.

### Groups are named by their start

A group's key is its first frame's timestamp, in the track's timescale (the key itself on an untimed track), not a sequence counter.

- `TrackProducer.appendGroup()` is `appendGroup(_ payload:timestamp:)`, which writes the first frame; a start at or before a group the track holds throws.

- `TrackProducer.createGroup(sequence:)` is `createGroup(_ payload:timestamp:)` on the track's `requests()` handle, a `TrackRequests`; use `appendGroup` for groups that arrive in order. Groups below a created one that the track never produced stay owed while a `TrackRequests` handle lives, and are skipped once the last one is released.

- `writeFrame(_:timestampUs:)` on a track or group is `writeFrame(_:timestamp:)`, with no default.

- `GroupConsumer.sequence` and `GroupProducer.sequence` are `start`; `MediaGroupConsumer.sequence` is `Media.GroupConsumer.start`.

- `fetchGroup(name:sequence:options:)` is `fetchGroup(name:start:options:)`.

- `finish(at finalSequence:)` is `finish(at finalStart:)`.

- `MediaProducer.seek(_:)` and `ContainerProducer.seek(_:)` are gone: write the next frame at its timestamp, and a group starts there.

- `GroupProducer.abort(errorCode:)` is `abort()`, with no code: its readers end with a cancel (`.Protocol`, kind `.cancel`), and a reader still owed the group asks the track's requests for it again. Call `skip()` instead for a group that will never exist.

Declare groups you will not produce with `TrackRequests.skipGroups(start:end:)` (final) or `dropGroups(start:end:)` (dropped as not found), or `finish(at:)`, or serve them through `requests()`, so readers do not wait for them.

### Track info

- `TrackInfo.priority` is `Int8`, higher first, defaulting to 0, the midpoint (it was 127). To keep a value's moq-lite byte, subtract 128 from it, widening first so it doesn't trap: `Int8(Int16(old) - 128)`.
- `maxAgeUs: UInt64?` is `maxAge: TimeInterval?` and has no default: `nil` sets no publisher limit, and `0` serves only the live edge. Pass `maxAge: 5` where you relied on 0.5's 5 s default. A `nil` `TrackInfo` means priority 0, untimed, and a zero max age.
- `timescale: nil` is untimed instead of microseconds (see Timestamps).
- New, defaulted: `refresh: TrackRefresh` (`TrackRefresh(ratio:interval:)`, when a subscriber asks the publisher for a new group) and `compression: Compression?` (`Compression.deflate()`).

### Subscriptions take a `Delay` and ranges

`Subscription` is `{ delay: Delay, ranges: [Subscription.Range]? }`, and `Subscription(...)` must name `delay`. Start from `Subscription.default` (no `min`, a zero `max`), which is what a `nil` subscription means and matches 0.5's `Subscription()`.

- `maxAgeUs: n` is `delay: Delay(min: nil, max: Double(n) / 1_000_000)`. `Delay.max` (`nil` for no subscriber limit) is how far a non-latest group may fall behind before it is skipped, and how far newer media may run past a missing group before a decoder gives it up. `Delay.min`, when stated, makes a range with no start a live join that far behind the live edge; `nil` reaches back as far as `max` allows.
- `priority` moves to each range: `Subscription.Range(priority:)`, `Int8`, higher first. Before moq-lite-07 the publisher serves one priority per subscription, the highest any range asks.
- `groupStart` and `groupEnd` are `ranges`. A `Subscription.Range(start:end:priority:order:)` spans the group containing `start` through the group containing `end`, each `Timestamp.unscaled(t)` in the track's timescale, with `end` inclusive. A `nil` start is placed by `delay`, a `nil` end follows the live edge, and `order` (`.ascending` / `.descending`, `nil` for newest first) picks which group goes first. Where `groupEnd` was `0`, pass `ranges: []`. A range with a start is a history floor whose groups never go stale, unlike a live join's `max`: to keep a live subscription's age budget above a floor, leave the range's start unset, so `delay` places it, keep any `end`, and skip groups below the floor in your read loop. A subscription reads only the groups its ranges cover.
- `FetchGroupOptions.priority` is `Int8`.
- `TrackConsumer.update(subscription:)` now `throws`.

```swift
// A live read keeping 0.5's half-second age budget: no start, so `delay` places it.
let sub = Subscription(delay: Delay(min: nil, max: 0.5), ranges: [Subscription.Range(priority: 1)])
// Skip groups below a former `groupStart` in the read loop instead of starting there.
```

### Reading tracks

- `TrackConsumer.info()` no longer throws.
- `recvGroup()` and `groupsAsArrived` return groups already held in the subscription's group order, newest first by default, instead of arrival order. A reader that keeps up sees no change; ask `order: .ascending` on its range, or iterate the consumer, for oldest first.
- `TrackConsumer.readFrame()` reads past a group that failed, a publisher's group abort included, instead of ending the track with its error.
- `TrackProducer.abort(errorCode:)` is gone: call `close()`, or release the producer, to stop a track unfinished. To refuse a requested track with a code, call `TrackRequest.reject(errorCode:)` before accepting it.
- A track handle closed or released without `finish()` ends its readers with `MoqError.Dropped` (protocol `Internal` across a moq-lite session, `MoqError.Internal` across moq-transport). `BroadcastProducer.close()` ends every track still open on it with `Unroutable` (`Internal` to a moq-transport reader), and their later calls throw `Closed`: finish each track, and the catalog, first for a clean end.
- A finished track stays listed, with its catalog rendition and demand, until its broadcast closes; publish a replacement under a new name.

### Datagrams are their own tracks

`TrackProducer.appendDatagram(_:timestampUs:)`, `TrackConsumer.recvDatagram()`, and `TrackConsumer.datagrams` are gone. Create a datagram track with `BroadcastProducer.createDatagrams(name:info:)` and write with `DatagramProducer.write(_ payload:timestamp:)`; read with `BroadcastConsumer.datagrams(name:)`, whose `DatagramConsumer` has `recv()` and is an `AsyncSequence`. `Datagram` is `{timestamp, payload}` with no `sequence`: a datagram is keyed by its timestamp, so give each one on a track a unique timestamp. `DatagramInfo` holds `priority` and an optional `timescale`. Serve them on demand through `BroadcastRequests.datagrams()`, whose `requested()` yields `DatagramRequest`s.

### Demand is `wanted`

`TrackDemand.isUsed`, `used()`, and `unused()` are `wanted: Bool` and `wantedChanged() -> Bool`, which waits for the value to change and returns it (the first call returns at once). Loop on `wantedChanged()` until `true` where you awaited `used()`, and `false` where you awaited `unused()`. `refresh()` waits for a subscriber's request for a new group.

Producers no longer carry `name`, `used()`, or `unused()`: read them through `demand()`, whose `TrackDemand.name` names the track.

### Request handlers are `requests()` and serve fills

| 0.5 | 0.22 |
| --- | --- |
| `BroadcastProducer.dynamic()` / `BroadcastDynamic` | `requests()` / `BroadcastRequests` |
| `BroadcastDynamic.requestedTrack()` (throws `Closed` at the end) | `requestedTrack()`, `nil` at the end |
| `TrackRequest.abort(errorCode:)` | `reject(errorCode:)` |
| `TrackRequest.dynamic()`, `TrackProducer.dynamic()` / `TrackDynamic` | `requests()` / `TrackRequests` |
| `TrackDynamic.requestedGroup()` / `GroupRequest` | `requestedFill()`, `nil` at the end / `Fill` |

A `Fill` is a run of groups the cache lacks, `start` (`Position`) to the exclusive `end`, at `try fill.priority` and `try fill.order`, which throw `Cancelled` after `fill.cancel()`. Serve it by looping on `try await fill.wantedChanged()` until it returns `nil`, calling `fill.accept(start:)` for each group it returns and writing that group; `wantedChanged()` returns the next group only once every group accepted so far reached a reader. Drop groups you cannot serve with `dropGroups(start:end:)`, and check `isWanted(start:)` or await `unwanted(start:)` to stop early. Serve each fill in its own task. `GroupRequest.abort(errorCode:)` has no counterpart: drop the groups instead.

`TrackRequest.demand()` is new.

### `Allocator`

`Bandwidth` is `Allocator`, `Session.bandwidth()` is `allocator()`, and `Reservation.grant()` is `rate()`. `reserve(track:maxBps:)` is `reserve(demand:maxBps:)`, taking the track's `demand()`, and no longer throws. A reservation nobody watches reports its would-be share instead of `nil`; `nil` now means only "no estimate", so check the track's demand to hold while unwatched. The producers' `bandwidth:` parameter keeps its name and takes an `Allocator`.

### Media lives in `Media`, `Audio`, and `Video`

The root catalog and codec aliases move into namespaces. `Video` and `Audio` are now namespaces, so the catalog renditions are `Media.Video` and `Media.Audio`.

| 0.5 | 0.22 |
| --- | --- |
| `Catalog`, `Video`, `Audio`, `VideoHint`, `VideoProperties`, `Dimensions`, `Container`, `MediaFrame`, `AudioFormat`, `VideoFormat`, `ContainerFormat` | `Media.Catalog`, `Media.Video`, `Media.Audio`, `Media.VideoHint`, ... |
| `AudioFrame`, `AudioCodec`, `AudioSampleFormat`, `AudioEncoderInput`, `AudioEncoderOutput`, `AudioDecoderOutput` | `Audio.Frame`, `Audio.Codec`, `Audio.SampleFormat`, `Audio.EncoderInput`, `Audio.EncoderOutput`, `Audio.DecoderOutput` |
| `VideoFrame`, `VideoCodec`, `VideoPixelFormat`, `VideoEncoderInput`, `VideoEncoderOutput`, `VideoDecoderOutput`, `VideoDecodedFrame`, `VideoEncoderKind` | `Video.Frame`, `Video.Codec`, `Video.PixelFormat`, `Video.EncoderInput`, `Video.EncoderOutput`, `Video.DecoderOutput`, `Video.DecodedFrame`, `Video.Backend` |
| `broadcast.subscribeCatalog()` / `CatalogConsumer` | `Media.CatalogConsumer.subscribe(broadcast:delay:)` |
| `broadcast.subscribeMedia(name:container:subscription:)` / `MediaConsumer` | `Media.TrackConsumer.subscribe(broadcast:config: Media.TrackConfig(rendition:subscription:))` |
| `broadcast.fetchMediaGroup(name:sequence:container:options:)` | `Media.GroupConsumer.fetch(broadcast:config: Media.GroupConfig(rendition:start:options:))` |
| `broadcast.decodeAudio(name:catalogAudio:output:)` / `AudioConsumer` | `Audio.Consumer.subscribe(broadcast:config: Audio.TrackConfig(id:rendition:output:))` |
| `broadcast.decodeVideo(name:catalogVideo:output:)` / `VideoConsumer` | `Video.Consumer.subscribe(broadcast:config: Video.TrackConfig(id:rendition:output:))`, `output` defaulted |
| `broadcast.publishAudio(format:initData:label:track:)` / `MediaProducer` | `Media.TrackProducer.audio(broadcast:initData: Media.AudioInit(format:data:label:), target: .named(name:))` |
| `broadcast.publishVideo(format:initData:label:hint:track:)` | `Media.TrackProducer.video(broadcast:initData: Media.VideoInit(format:data:label:hint:), target:)` |
| `publishAudio(on:...)`, `publishVideo(on:...)` | `target: .requested(request)` |
| `publishVideoStream(...)` / `MediaStreamProducer` | `Media.TrackStreamProducer.video(broadcast:initData:target:)` |
| `publishContainer(format:initData:)`, `publishContainerStream(format:)` / `ContainerStreamProducer` | `Media.ContainerProducer(broadcast:initData: Media.ContainerInit(format:data:))`, with empty `data` for a byte stream split anywhere |
| `setVideoProperties`, `setCatalogSection`, `removeCatalogSection` | `Media.CatalogProducer(broadcast:)` `.setVideoProperties`, `.setSection(name:json:)`, `.removeSection(name:)` |
| `encodeAudio(name:input:output:bandwidth:)` / `AudioProducer` | `Audio.Producer(catalog: Media.CatalogProducer(broadcast:), input:output:track:bandwidth:)` |
| `encodeVideo(input:output:bandwidth:)` / `VideoProducer` | `try await Video.Producer(catalog:input:output:track:bandwidth:lower:)` |

The track name moves from `publishAudio`/`publishVideo`'s `track:` and `VideoEncoderOutput.track` to the producer's `target: .named(name:)` or `track:`. `BroadcastConsumer.resolve(_ reference: String?)` is `resolve(_ rendition: Media.Rendition)`, and the rendition-based consumers resolve a `broadcast` reference themselves; one that names a sibling nothing announces yet now waits for it instead of failing as unroutable, so cancel the task to bound it.

- Format selectors are objects: call a constructor where you named a case, such as `Media.AudioFormat.opus()`, `Media.ContainerFormat.fmp4()`, `Audio.SampleFormat.f32()`, `Video.Codec.h264()`, and `Video.PixelFormat.rgba()`, and compare with `==` or `name()`. The Annex B video formats `.avc3` and `.hev1` are `Media.VideoFormat.h264()` and `.h265()`.
- `Media.ContainerFormat.fmp4()` publishes one Legacy frame per sample instead of one CMAF frame per fragment.
- `Media.Container` gains `.raw`, `.cts`, and `.unknown`: an exhaustive switch needs the arms, and subscribing to an unknown one fails with `UnsupportedConfig`.
- `Media.TrackConsumer` and `Media.GroupConsumer` yield `Media.Read`, `Audio.Consumer` yields `Audio.Read`, and `Video.Consumer` yields `Video.Read`, instead of frames: match `.frame`, `.gap(timestamp:duration:)` (media lost; what follows does not continue what came before), `.end` (the publisher stopped its encoder), and `.unknown` (a kind this version cannot name yet, carrying no media: read past it).
- `MediaProducer.flush(timestampUs:)` is gone: delete the call. `Media.TrackProducer.writeFrame(_:timestamp:)` requires a timestamp.
- `Media.CatalogConsumer.subscribe(broadcast:delay:)` (delay `0`, the newest catalog, by default) throws for a missing or refused catalog instead of failing the first `next()`. `Media.Catalog` gains `timestamp`, so a constructed one names it.
- `Media.Video.stalled` is `enabled`, defaulting to `true` with the meaning inverted, and `Media.Audio` gains `enabled`. Both gain defaulted `track`; `Media.Video` gains `preference` (higher preferred), and `Media.Audio` gains `jitter` and `warmup`.

### Codec records

- `Audio.DecoderOutput.maxAgeUs` and `Video.DecoderOutput.maxAgeUs` are `delay: Delay?` (`Delay(min: nil, max: old / 1_000_000)`); `delay.min` is the playout delay where a cold join starts. `Audio.DecoderOutput` gains `estimate: Bool = true`; set `false` with a stated `min` for a fixed playout delay.
- `Video.DecoderOutput.format` is gone: `Video.DecodedFrame` is an object with `timestamp()`, `width()`, `height()`, `pixels(format:)`, `surface()`, and `close()`. Call `try frame.pixels(format: .rgba())` instead of reading `data`, and set `surface: true` on the output to keep the decoder's native surface, read with `try frame.surface()`. `close()` returns the surface to the decoder before the frame is released; both reads throw `Closed` after it.
- `Audio.EncoderOutput.frameDurationUs` is `frameDuration: TimeInterval?`: pass `nil` for the codec's own frame. Its `bitrate` is `UInt64?`, widened from `UInt32?`.
- `Video.EncoderOutput.gop` is `join: TimeInterval?`, the group duration (a zero is refused), and `kind: VideoEncoderKind` is `backend: Video.Backend?` without `.auto`: leave it `nil` for automatic selection. `Video.DecoderOutput` takes the same `backend:`; set `.software` there to decode H.264 with OpenH264.
- `Video.EncoderInput.framerate` is `Video.FrameRate(numerator:denominator:)`, such as `Video.FrameRate(numerator: 30000, denominator: 1001)`.
- `Video.Producer`'s initializer and `requested(...)` are `async throws`, and its `write`, `cut`, `setBitrate`, and `finish` are `async`: await each before the next.
- `AudioProducer.resetEpoch()` is `Audio.Producer.reanchor()`.

### JSON tracks wrap a raw track

| 0.5 | 0.22 |
| --- | --- |
| `publishJsonSnapshot(name:of:deltaRatio:compression:)` | `Json.SnapshotProducer<Value>(broadcast:track: try broadcast.publishTrack(name:info:), deltas:)` |
| `publishJsonStream(name:of:compression:)` | `Json.StreamProducer<Value>(broadcast:track:)` |
| `subscribeJsonSnapshot(name:as:compression:)` | `Json.SnapshotConsumer<Value>(broadcast:name:priority:delay:)` |
| `subscribeJsonStream(name:as:compression:)` | `Json.StreamConsumer<Value>(track: try await broadcast.subscribeTrack(name:))` |

- `compression:` is gone from both sides: publish the track with `TrackInfo(compression: .deflate())`, and a consumer reads it with no option of its own.
- `deltaRatio:` is `deltas: Bool` (default `true`): pass `deltas: false` where you passed `deltaRatio: 0`, and drop it otherwise. Publish the track with `TrackInfo(refresh: TrackRefresh(ratio: n))` so a joiner gets the value restated in a fresh group.
- `update(_:)` and `append(_:)` require a `timestamp:` on the broadcast clock, read with `Media.CatalogProducer(broadcast:).now()`, and their track needs a timescale.
- Consumers yield `Json.Timed<Value>` (`value`, `timestamp`) instead of the bare value.
- The snapshot consumer subscribes to the track itself, at a zero `delay.max` and `priority` (default 0), and a refused subscription throws from the first read. `next()` yields each state in order, skipping every group a newer one supersedes; call `latest()` for the newest.

### Additive

No migration: `GroupProducer.ready(size:)` (await before each `writeFrame` so the fastest reader paces the writer), `GroupProducer.finish(at:)`, `TrackProducer.largest()`, `TrackConsumer.refresh()`, `BroadcastConsumer.closed()` and `subscribeMeta(name:subscription:)`, `Session.tokens()`, `grants()`, `credential(_:)`, `viewers()`, `Route.setAuth(_:)`, `Request.peerImplementation`, `MoqError.retry`, `Media.Timebase`, `Json.WindowProducer` / `WindowConsumer`, `Audio.Encoder`, `Video.Encoder`, `Audio.Producer.requested` / `Video.Producer.requested`, `RateControl`, `versions()`, `idleTimeoutDefaults()` (the QUIC and QMux idle timeouts to display while `QuicConfig.idleTimeout` is `nil`), `Client(implementation:)` and `Server(implementation:)` (your own product tokens, advertised ahead of the package's), `OriginProducer(proxy:)`, `GroupProducer.skip()`, `TrackRequests.dropGroups(start:end:)`, and `cancel()` on `Reservation`, `Viewer`, `TrackDemand`, and `Fill` to release each before the handle. `Audio.Encoder` opens with `try await Audio.Encoder(output:)`, and its `encode`, `flush`, `setBitrate`, and `finish` are `async`.

## 0.4 -> 0.5

### Publish split by kind

`publishMedia` is `publishAudio`, `publishVideo`, or `publishContainer`, each taking its own init.
The raw encoder paths that used to be `publishAudio` / `publishVideo` are `encodeAudio` / `encodeVideo`.

### Renames

| Before | After |
| --- | --- |
| millisecond durations | microseconds (`maxAgeUs`, `Backoff.initialUs`) |
| `estimatedSendBitrate` / `estimatedRecvBitrate` | `estimatedSendRate` / `estimatedRecvRate` |
| `setTlsDisableVerify(true)` | `setTlsVerify(false)` |
| `Announced` / `Announcement` | `AnnounceConsumer` / `AnnounceUpdate` |
| `BroadcastRequest.abort` | `reject` |
| `OriginOptions` | `OriginConfig` |

### Errors are structured

`MoqError.Protocol` carries `details` (scope, wire code, kind) instead of a flattened message.
Setters throw (`.Busy` during connect or listen) instead of dropping the value.
Track and group `finish()` keep the handle open, so a later `abort()` can still run.
Match `MoqError.Protocol(let details)` and read `details.kind` and `details.code`, and call setters with `try`.
