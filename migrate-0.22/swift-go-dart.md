# 0.22 migration ledger: Swift, Go, and Dart

## swift (Moq 0.5.2 -> 0.22)

Published: `0.5.2` (tag `0.5.2` on moq-dev/moq-swift; `origin/release:swift/VERSION`). HEAD's `swift/VERSION` reads `0.5.1`, behind the published `0.5.2`; the cut sets `0.22.0` anyway.

### Corrections to `## Unreleased`

The section is layered history from main-only intermediates (instances, anchors, `Video.Gop`, `AnnounceRoute`, `Publication`, sockets, `maxDelayUs`, `maxAgeUnlimited`, `abortUnwanted`, `.cmaf`, `Json.Timed.timestampUs`, `restart`/`takeover` events, `GroupRequest` methods "unchanged", ...), and roughly two thirds of its 58 entries are wrong or describe API no release had. Per-entry corrections are unworkable, so replace everything between `## Unreleased` and `## 0.4 -> 0.5` with the section below. It states the net change from the published 0.5.2 source, verified against `origin/release:swift/Sources/Moq` and HEAD `swift/Sources/Moq` plus the generated `rs/moq-ffi` records the aliases re-export.

Dropped outright (no release had them, or a later PR reversed them): "Socket sessions" (socket and TCP halves, #9029/#8772; `GroupProducer.ready(size:)` is kept below as additive), "Catalog renditions carry their warmup" for video (#8960; audio `warmup` is additive), "Separate datagram tracks" `append`/`insert` (#9965), "Authored tracks default to a zero max age" `maxAgeUnlimited` (#8948), "Viewer targets are bounded" (`Viewers` is new; only the `OutOfRange` case survives), "`lower` is a `Media.Producer`" (`lower` is new), "Announcement captures are required" (#9800 removed captures), "Compression moves to the track" `Flate` (Swift 0.5.2 had no `Flate`), "`announce` takes an `AnnounceRoute`", "Catalog references carry their instance" instance half (#9807), "Rebuild the matching raw bindings" (checksum only), "Anchors can name a time" (#9265 removed anchors), "Track demand reports the wanted group" (#9054 made it `Bool`), "`Following.available()` waits for the next publisher instance" (#7678), "`CongestionControl` gained `none`" (`CongestionControl` is new; #8944 renamed its cases), "Announcements are events with a restart" (#7678/#9151), "Subscriber staleness is `maxDelayUs`" (#7697), "`ContainerFormat.fmp4` ... pass `.cmaf`" (#6449 removed `cmaf`), "Native codecs ... `Video.Gop.keyframe(interval:)`" (#8121), "Timestamps are optional" (#6946/#8638 made them required records).

Replace with:

> ### Configuration is passed at init
>
> `Client` and `Server` take every setting as an initializer argument and throw `MoqError.Config` for a value the native side cannot use. The setters are gone.
>
> | 0.5 | 0.22 |
> | --- | --- |
> | `Client()` then setters | `try Client(bind:versions:tokens:timeout:timeoutUnlimited:race:resolutionDelay:tls:quic:websocket:once:backoff:publish:consume:)`, every argument defaulted |
> | `setTlsVerify(false)` | `tls: ClientTls(insecure: true)` |
> | `setTlsRoots`, `setTlsSystemRoots`, `setTlsFingerprints`, `setTlsCert`, `setTlsKey` | `ClientTls(roots:systemRoots:fingerprints:cert:key:)` |
> | `bind(_:)` | `bind:` |
> | `setQuicMaxStreams(n)` | `quic: QuicConfig(maxStreams: n)` |
> | `setWebsocketEnabled(b)`, `setWebsocketDelay(us)` | `websocket: WebSocketConfig(enabled: b, delay: seconds)` |
> | `setPublish`, `setConsume` | `publish:`, `consume:` |
> | `setReconnect(false)` | `once: true` |
> | `setBackoff(b)` | `backoff: b` |
> | `Server()` then `bind`, `setTlsCert`, `setTlsKey`, `generateTls(hostnames:)` | `try Server(bind:versions:tls: ServerTls(cert:key:generate:), quic:publish:consume:)` |
> | `Server.setPublish`, `setConsume` | `Server(publish:consume:)` |
> | `Request.setPublish`, `setConsume` | `request.accept(publish:consume:)`, where `nil` inherits the server's origin |
>
> `Backoff` fields are `TimeInterval?` seconds: `initialUs`, `maxUs`, and `timeoutUs` are `initial`, `max`, and `timeout`, and `multiplier` is optional. A `nil` field keeps its default and zero means zero: `timeout: 0` gives up at the first failure, so where you passed `timeoutUs: 0` to retry forever, pass `timeout: nil`. `maxUnlimited: true` lifts the cap on the delay.
>
> A zero `timeout`, `quic.idleTimeout`, or `quic.pingInterval` is refused; pass `timeoutUnlimited: true`, `QuicConfig(idleTimeoutUnlimited: true)`, or a `nil` `pingInterval` instead.
>
> `SSLKEYLOGFILE` alone no longer writes TLS session secrets: set `QuicConfig(keylog: true)` as well, and without `SSLKEYLOGFILE` the client or server refuses to build.
>
> ```swift
> let client = try Client(tls: ClientTls(insecure: true), once: true)
> ```
>
> ### `connect` fails fast, and sessions report a state
>
> `Client.connect(to:)` still resolves once the session is established, but the first dial is no longer retried: it throws the dial's error, or the relay's refusal of the credential, and an app started before its relay is reachable calls it again. A session counts as established once the peer accepts its credential (on moq-lite 03/04, which never answer, once it stays up 1 s). Backoff paces only redials of an established session.
>
> - `Session.status()` and `ConnectionStatus` are `state()` and `stateChanged(after: state.revision)`, returning `ConnectionState` (`revision`, `connects`, `phase`). Match the phase's data: `.connecting(failure:)`, `.connected(version:)`, `.disconnected(failure:)`, `.migrating(version:failure:)`, `.closed(failure:)`.
> - `Session.epoch()` is `state().connects`.
> - `Session.shutdown()` still returns at once but now requests a draining close; `try await session.closed()` waits for it and throws delivery failures. `drain()` is gone: call `shutdown()`, then `try await session.closed()`. Call `cancel(code: 0)` to close at once, as `shutdown()` did.
> - `Session.bandwidth()` is `allocator()` (see `Allocator` below).
> - `ConnectionStats.rttUs` is `rtt: TimeInterval?`, and `estimatedRecvRateBps` is gone: hold the `BandwidthConsumer` that `Session.recvBandwidth()` returns (`nil` when the version has no PROBE), read `rate()` or wait with `rateChanged()`, and release it to stop probing.
>
> ### Errors
>
> - Cases that carried a positional string take a `reason:` label: `.Transport(reason:)`, `.Internal(reason:)`, `.Connect(reason:)`, and so on.
> - `.Reject` is gone (nothing produced it), `.InvalidRoute` is gone, and `.InvalidPattern` is `.InvalidPrefix(reason:)`.
> - New cases for exhaustive switches: `.Dropped`, `.Expired`, `.InvalidPrefix`, `.InvalidIdentity`, `.Config`, `.UnsupportedCatalog`, `.UnsupportedConfig`, and `.OutOfRange`. Audio and video subscribe setup throw `.UnsupportedConfig` when no decoder accepts the rendition: try another rendition there. Audio and video errors that wrap a transport, container, or timestamp failure arrive as that failure (`.Protocol`, `.NotFound`, `.Closed`, `.TimeOverflow`, ...) instead of `.Audio` or `.Video`.
> - `ProtocolKind` loses `.keyValueFormatting` (compare `code` instead) and `.sessionClosed` (a closed session reads as `MoqError.Closed`), and gains `.tooManyRequests`, `.expired`, `.malformedAuthToken`, `.unsupported`, `.controlTimeout`, `.groupTooLarge`, and `.skip`.
> - `Transport` loses `.iroh` and gains `.webTransport` (`.quic` now means raw QUIC only), `.tls`, and `.unknown`.
> - A panic in a background task throws `.Task(reason:)` with the panic message, and other objects keep running.
> - `Request.reject(code:)` takes an application code only: 401 and 403 no longer mean unauthorized. Call `try await request.rejectUnauthorized()`.
>
> ### Publishing goes through a `Route` or a `Claim`
>
> | 0.5 | 0.22 |
> | --- | --- |
> | `OriginProducer.createBroadcast(path:)` then `broadcast.announce(route:)` | `let route = try origin.route(path:hidden:cost:identity:)`, filling `route.broadcast` |
> | `BroadcastProducer.announce(route:)` (re-price) / `unannounce()` | `Route.setCost(_:)` / `withdraw()`, and `announce()` to show it again |
> | `OriginProducer.dynamic(prefix:route:)` / `OriginDynamic` | `origin.claim(prefix:hidden:cost:identity:)` / `Claim` |
> | `OriginDynamic.requestedBroadcast()` (throws `Closed` at the end) | `Claim.requested()`, `nil` once the claim is retracted or the origin closes; or iterate the claim |
> | `OriginDynamic.update(route:)` | `Claim.setCost(_:)` |
> | `BroadcastRequest.accept(broadcast:)` | `request.route(hidden:cost:identity:)`, filling `route.broadcast`; or `request.serve(broadcast:)` with a `BroadcastConsumer` you hold |
> | `Route` (the announced record) | `RouteInfo` (`cost`, `identity`, `available`); `hops` and `cold` are gone |
>
> A route is visible at once unless created `hidden: true`; to keep the 0.5 create-then-announce order, create it hidden, fill the catalog, then call `announce()`. Hold the `Route` or `Claim` while it should stay announced: releasing or cancelling it retracts it, and a `BroadcastProducer` alone no longer keeps it announced. `BroadcastProducer.close()` still ends both.
>
> Pass `identity: StableIdentity(id: camera, epoch: run)` to publish a stable stream, or omit it for a fresh one. `Route.identity` and `Claim.identity` report the `Identity` to pass when pinning a subscriber to that stream.
>
> ### Announcements are a listing
>
> `announced(prefix:filter:hidden:)` is `announced(prefix:hidden:)`: the `filter` is gone. The prefix must be canonical and hold no `*` (`"live/"` is `"live"`), and a prefix outside the consumer's scope throws `Unauthorized` instead of listing nothing. Only routes at or beneath the prefix are listed; a route on a shorter prefix that covers it is not, so resolve such a path with `request(path:)`.
>
> `AnnounceConsumer` yields `AnnounceEvent` instead of `AnnounceUpdate`: `.present(announce:)` when a path becomes present (`active == true`) and `.absent(announce:)` when it goes. `Announce` carries `prefix` and `route: RouteInfo`; `captures` is gone, so derive it from `prefix`. A path whose route or publisher identity changes stays present and is not reported again; hold `follow(path:)` to see the broadcast change.
>
> ### `request` and `follow`
>
> `OriginConsumer.requestBroadcast(path:)` is `request(path:identity:)`, `announcedBroadcast(path:)` is `follow(path:identity:)`, and `AnnouncedBroadcast` is `Following`. A non-`nil` `identity` refuses every other publisher stream. `request` retries as the routes covering the path change and fails as unroutable only once discovery has synced with no covering route. It owns the discovery of its path, so it needs no `announced()` stream beside it.
>
> `Following.available()` returns `BroadcastConsumer?`: after the first call, it returns `nil` once the path goes offline (or, when pinned with `identity:`, once another stream takes it over), and the next call returns whatever serves the path next. The first call never returns `nil`. It no longer throws `Closed` on cancel.
>
> ```swift
> let following = try session.consume.follow(path: "live/camera")
> while true {
>     guard let broadcast = try await following.available() else { continue } // offline until the next stream
>     play(broadcast)
> }
> ```
>
> On moq-lite, a client session asks its relay for announcements only under paths something watches, through `announced()`, `request(path:)`, or `follow(path:)`, instead of its whole scope at connect.
>
> Publishing, serving, or requesting a path with a leading, trailing, or doubled `/` throws instead of collapsing it.
>
> ### Timestamps are exact `Timestamp` records
>
> Every `timestampUs: UInt64` is `timestamp: Timestamp`, a `{value, scale}` record: `Frame`, `Media.MediaFrame`, `Datagram`, `Audio.Frame`, `Video.Frame`, `Video.DecodedFrame.timestamp()`, `Json.Timed`, and `Media.CatalogProducer.now()`. Write `Timestamp(value: us, scale: 1_000_000)` where you passed microseconds; `Timestamp(_ duration: Duration)` and `.duration` convert (macOS 13 / iOS 16). A write at another scale is converted to the track's; a `value` past `2^61 - 1` throws `TimeOverflow`, as does a received one, which fails its group as malformed.
>
> Timestamps are required on every write. A track whose `TrackInfo.timescale` is `nil`, now the default, is untimed: it carries `Timestamp.unscaled(key)` instead, the group's key, and reads return the same. Pass `TrackInfo(maxAge: 5, timescale: 1_000_000)` to keep 0.5's microsecond default.
>
> ### Groups are named by their start
>
> A group's key is its first frame's timestamp, in the track's timescale (the key itself on an untimed track), not a sequence counter.
>
> - `TrackProducer.appendGroup()` is `appendGroup(_ payload:timestamp:)`, which writes the first frame; a start at or before a group the track holds throws.
> - `createGroup(sequence:)` is `createGroup(_ payload:timestamp:)`.
> - `writeFrame(_:timestampUs:)` on a track or group is `writeFrame(_:timestamp:)`, with no default.
> - `GroupConsumer.sequence` and `GroupProducer.sequence` are `start`; `MediaGroupConsumer.sequence` is `Media.GroupConsumer.start`.
> - `fetchGroup(name:sequence:options:)` is `fetchGroup(name:start:options:)`.
> - `finish(at finalSequence:)` is `finish(at finalStart:)`.
> - `MediaProducer.seek(_:)` and `ContainerProducer.seek(_:)` are gone: write the next frame at its timestamp, and a group starts there.
>
> Declare groups `createGroup` leaves out with `TrackProducer.skipGroups(start:end:)` or `finish(at:)`, or serve them through `requests()`, so readers do not wait for them.
>
> ### Track info
>
> - `TrackInfo.priority` is `Int8`, higher first, defaulting to 0, the midpoint (it was 127). To keep a value's moq-lite byte, subtract 128 from it, widening first so it doesn't trap: `Int8(Int16(old) - 128)`.
> - `maxAgeUs: UInt64?` is `maxAge: TimeInterval?` and has no default: `nil` sets no publisher limit, and `0` serves only the live edge. Pass `maxAge: 5` where you relied on 0.5's 5 s default. A `nil` `TrackInfo` means priority 0, untimed, and a zero max age.
> - `timescale: nil` is untimed instead of microseconds (see Timestamps).
> - New, defaulted: `refresh: TrackRefresh` (`TrackRefresh(ratio:interval:)`, when a subscriber asks the publisher for a new group) and `compression: Compression?` (`Compression.deflate()`).
>
> ### Subscriptions take a `Delay` and ranges
>
> `Subscription` is `{ delay: Delay, ranges: [Subscription.Range]? }`, and `Subscription(...)` must name `delay`. Start from `Subscription.default` (no `min`, a zero `max`), which is what a `nil` subscription means and matches 0.5's `Subscription()`.
>
> - `maxAgeUs: n` is `delay: Delay(min: nil, max: Double(n) / 1_000_000)`. `Delay.max` (`nil` for no subscriber limit) is how far a non-latest group may fall behind before it is skipped, and how far newer media may run past a missing group before a decoder gives it up. `Delay.min`, when stated, makes a range with no start a live join that far behind the live edge; `nil` reaches back as far as `max` allows.
> - `priority` moves to each range: `Subscription.Range(priority:)`, `Int8`, higher first. Before moq-lite-07 the publisher serves one priority per subscription, the highest any range asks.
> - `groupStart` and `groupEnd` are `ranges`. A `Subscription.Range(start:end:priority:order:)` spans the group containing `start` through the group containing `end`, each `Timestamp.unscaled(t)` in the track's timescale, with `end` inclusive. A `nil` start is placed by `delay`, a `nil` end follows the live edge, and `order` (`.ascending` / `.descending`, `nil` for newest first) picks which group goes first. Where `groupEnd` was `0`, pass `ranges: []`. A subscription reads only the groups its ranges cover.
> - `FetchGroupOptions.priority` is `Int8`.
> - `TrackConsumer.update(subscription:)` now `throws`.
>
> ```swift
> let sub = Subscription(delay: Delay(min: nil, max: 0.5), ranges: [Subscription.Range(start: .unscaled(start), priority: 1)])
> ```
>
> ### Reading tracks
>
> - `TrackConsumer.info()` no longer throws.
> - `recvGroup()` and `groupsAsArrived` return groups already held in the subscription's group order, newest first by default, instead of arrival order. A reader that keeps up sees no change; ask `order: .ascending` on its range, or iterate the consumer, for oldest first.
> - `TrackConsumer.readFrame()` reads past a group that failed, a publisher's group abort included, instead of ending the track with its error.
> - A track handle released without `finish()` or `abort` ends its readers with `MoqError.Dropped` (protocol `Internal` across a session). `BroadcastProducer.close()` ends every track still open on it with `Unroutable`, and their later calls throw `Closed`: finish each track, and the catalog, first for a clean end.
> - A finished track stays listed, with its catalog rendition and demand, until its broadcast closes; publish a replacement under a new name.
>
> ### Datagrams are their own tracks
>
> `TrackProducer.appendDatagram(_:timestampUs:)`, `TrackConsumer.recvDatagram()`, and `TrackConsumer.datagrams` are gone. Create a datagram track with `BroadcastProducer.createDatagrams(name:info:)` and write with `DatagramProducer.write(_ payload:timestamp:)`; read with `BroadcastConsumer.datagrams(name:)`, whose `DatagramConsumer` has `recv()` and is an `AsyncSequence`. `Datagram` is `{timestamp, payload}` with no `sequence`: a datagram is keyed by its timestamp, so give each one on a track a unique timestamp. `DatagramInfo` holds `priority` and an optional `timescale`. Serve them on demand through `BroadcastRequests.datagrams()`, whose `requested()` yields `DatagramRequest`s.
>
> ### Demand is `wanted`
>
> `TrackDemand.isUsed`, `used()`, and `unused()` are `wanted: Bool` and `wantedChanged() -> Bool`, which waits for the value to change and returns it (the first call returns at once). Loop on `wantedChanged()` until `true` where you awaited `used()`, and `false` where you awaited `unused()`. `refresh()` waits for a subscriber's request for a new group.
>
> Producers no longer carry `name`, `used()`, or `unused()`: read them through `demand()`, whose `TrackDemand.name` names the track.
>
> ### Request handlers are `requests()` and serve fills
>
> | 0.5 | 0.22 |
> | --- | --- |
> | `BroadcastProducer.dynamic()` / `BroadcastDynamic` | `requests()` / `BroadcastRequests` |
> | `BroadcastDynamic.requestedTrack()` (throws `Closed` at the end) | `requestedTrack()`, `nil` at the end |
> | `TrackRequest.abort(errorCode:)` | `reject(errorCode:)` |
> | `TrackRequest.dynamic()`, `TrackProducer.dynamic()` / `TrackDynamic` | `requests()` / `TrackRequests` |
> | `TrackDynamic.requestedGroup()` / `GroupRequest` | `requestedFill()`, `nil` at the end / `Fill` |
>
> A `Fill` is a run of groups the cache lacks, `start` (`Position`) to the exclusive `end`, at `priority` and `order`. Serve it by looping on `try await fill.wantedChanged()` until it returns `nil`, calling `fill.accept(start:)` for each group it returns and writing that group; `wantedChanged()` returns the next group only once every group accepted so far reached a reader. Drop groups you cannot serve with `dropGroups(start:end:)`, and check `isWanted(start:)` or await `unwanted(start:)` to stop early. Serve each fill in its own task. `GroupRequest.abort(errorCode:)` has no counterpart: drop the groups instead.
>
> `TrackRequest.demand()` is new.
>
> ### `Allocator`
>
> `Bandwidth` is `Allocator`, `Session.bandwidth()` is `allocator()`, and `Reservation.grant()` is `rate()`. `reserve(track:maxBps:)` is `reserve(demand:maxBps:)`, taking the track's `demand()`, and no longer throws. A reservation nobody watches reports its would-be share instead of `nil`; `nil` now means only "no estimate", so check the track's demand to hold while unwatched. The producers' `bandwidth:` parameter keeps its name and takes an `Allocator`.
>
> ### Media lives in `Media`, `Audio`, and `Video`
>
> The root catalog and codec aliases move into namespaces. `Video` and `Audio` are now namespaces, so the catalog renditions are `Media.Video` and `Media.Audio`.
>
> | 0.5 | 0.22 |
> | --- | --- |
> | `Catalog`, `Video`, `Audio`, `VideoHint`, `VideoProperties`, `Dimensions`, `Container`, `MediaFrame`, `AudioFormat`, `VideoFormat`, `ContainerFormat` | `Media.Catalog`, `Media.Video`, `Media.Audio`, `Media.VideoHint`, ... |
> | `AudioFrame`, `AudioCodec`, `AudioSampleFormat`, `AudioEncoderInput`, `AudioEncoderOutput`, `AudioDecoderOutput` | `Audio.Frame`, `Audio.Codec`, `Audio.SampleFormat`, `Audio.EncoderInput`, `Audio.EncoderOutput`, `Audio.DecoderOutput` |
> | `VideoFrame`, `VideoCodec`, `VideoPixelFormat`, `VideoEncoderInput`, `VideoEncoderOutput`, `VideoDecoderOutput`, `VideoDecodedFrame`, `VideoEncoderKind` | `Video.Frame`, `Video.Codec`, `Video.PixelFormat`, `Video.EncoderInput`, `Video.EncoderOutput`, `Video.DecoderOutput`, `Video.DecodedFrame`, `Video.EncoderBackend` |
> | `broadcast.subscribeCatalog()` / `CatalogConsumer` | `Media.CatalogConsumer.subscribe(broadcast:delay:)` |
> | `broadcast.subscribeMedia(name:container:subscription:)` / `MediaConsumer` | `Media.TrackConsumer.subscribe(broadcast:config: Media.TrackConfig(rendition:subscription:))` |
> | `broadcast.fetchMediaGroup(name:sequence:container:options:)` | `Media.GroupConsumer.fetch(broadcast:config: Media.GroupConfig(rendition:start:options:))` |
> | `broadcast.decodeAudio(name:catalogAudio:output:)` / `AudioConsumer` | `Audio.Consumer.subscribe(broadcast:id:rendition:output:)` |
> | `broadcast.decodeVideo(name:catalogVideo:output:)` / `VideoConsumer` | `Video.Consumer.subscribe(broadcast:id:rendition:output:)` |
> | `broadcast.publishAudio(format:initData:label:track:)` / `MediaProducer` | `Media.TrackProducer.audio(broadcast:initData: Media.AudioInit(format:data:label:), target: .named(name:))` |
> | `broadcast.publishVideo(format:initData:label:hint:track:)` | `Media.TrackProducer.video(broadcast:initData: Media.VideoInit(format:data:label:hint:), target:)` |
> | `publishAudio(on:...)`, `publishVideo(on:...)` | `target: .requested(request)` |
> | `publishVideoStream(...)` / `MediaStreamProducer` | `Media.TrackStreamProducer.video(broadcast:initData:target:)` |
> | `publishContainer(format:initData:)`, `publishContainerStream(format:)` / `ContainerStreamProducer` | `Media.ContainerProducer(broadcast:initData: Media.ContainerInit(format:data:))`, with empty `data` for a byte stream split anywhere |
> | `setVideoProperties`, `setCatalogSection`, `removeCatalogSection` | `Media.CatalogProducer(broadcast:)` `.setVideoProperties`, `.setSection(name:json:)`, `.removeSection(name:)` |
> | `encodeAudio(name:input:output:bandwidth:)` / `AudioProducer` | `Audio.Producer(catalog: Media.CatalogProducer(broadcast:), input:output:track:bandwidth:)` |
> | `encodeVideo(input:output:bandwidth:)` / `VideoProducer` | `try await Video.Producer(catalog:input:output:track:bandwidth:lower:)` |
>
> The track name moves from `publishAudio`/`publishVideo`'s `track:` and `VideoEncoderOutput.track` to the producer's `target: .named(name:)` or `track:`. `BroadcastConsumer.resolve(_ reference: String?)` is `resolve(_ rendition: Media.Rendition)`, and the rendition-based consumers resolve a `broadcast` reference themselves; one that names a sibling nothing announces yet now waits for it instead of failing as unroutable, so cancel the task to bound it.
>
> - Format selectors are objects: call a constructor where you named a case, such as `Media.AudioFormat.opus()`, `Media.ContainerFormat.fmp4()`, `Video.Codec.h264()`, and `Video.PixelFormat.rgba()`, and compare with `==` or `name()`. The Annex B video formats `.avc3` and `.hev1` are `Media.VideoFormat.h264()` and `.h265()`.
> - `Media.ContainerFormat.fmp4()` publishes one Legacy frame per sample instead of one CMAF frame per fragment.
> - `Media.Container` gains `.raw`, `.cts`, and `.unknown`: an exhaustive switch needs the arms, and subscribing to an unknown one fails with `UnsupportedConfig`.
> - `Media.TrackConsumer` and `Media.GroupConsumer` yield `Media.Read`, `Audio.Consumer` yields `Audio.Read`, and `Video.Consumer` yields `Video.Read`, instead of frames: match `.frame`, `.gap(timestamp:duration:)` (media lost; what follows does not continue what came before), and `.end` (the publisher stopped its encoder).
> - `MediaProducer.flush(timestampUs:)` is gone: delete the call. `Media.TrackProducer.writeFrame(_:timestamp:)` requires a timestamp.
> - `Media.CatalogConsumer.subscribe(broadcast:delay:)` (delay `0`, the newest catalog, by default) throws for a missing or refused catalog instead of failing the first `next()`. `Media.Catalog` gains `timestamp`, so a constructed one names it.
> - `Media.Video.stalled` is `enabled`, defaulting to `true` with the meaning inverted, and `Media.Audio` gains `enabled`. Both gain defaulted `track`; `Media.Video` gains `preference` (higher preferred), and `Media.Audio` gains `jitter` and `warmup`.
>
> ### Codec records
>
> - `Audio.DecoderOutput.maxAgeUs` and `Video.DecoderOutput.maxAgeUs` are `delay: Delay?` (`Delay(min: nil, max: old / 1_000_000)`); `delay.min` is the playout delay where a cold join starts. `Audio.DecoderOutput` gains `estimate: Bool = true`; set `false` with a stated `min` for a fixed playout delay.
> - `Video.DecoderOutput.format` is gone: `Video.DecodedFrame` is an object with `timestamp()`, `width()`, `height()`, `pixels(format:)`, and `surface()`. Call `try frame.pixels(format: .rgba())` instead of reading `data`, and set `surface: true` on the output to keep the decoder's native surface.
> - `Audio.EncoderOutput.frameDurationUs` is `frameDuration: TimeInterval?`: pass `nil` for the codec's own frame.
> - `Video.EncoderOutput.gop` is `join: TimeInterval?`, the group duration (a zero is refused), and `kind: VideoEncoderKind` is `backend: Video.EncoderBackend?` without `.auto`: leave it `nil` for automatic selection.
> - `Video.EncoderInput.framerate` is `Video.FrameRate(numerator:denominator:)`, such as `Video.FrameRate(numerator: 30000, denominator: 1001)`.
> - `Video.Producer`'s initializer and `requested(...)` are `async throws`, and its `write`, `cut`, `setBitrate`, and `finish` are `async`: await each before the next.
> - `AudioProducer.resetEpoch()` is `Audio.Producer.reanchor()`.
>
> ### JSON tracks wrap a raw track
>
> | 0.5 | 0.22 |
> | --- | --- |
> | `publishJsonSnapshot(name:of:deltaRatio:compression:)` | `Json.SnapshotProducer<Value>(broadcast:track: try broadcast.publishTrack(name:info:), deltas:)` |
> | `publishJsonStream(name:of:compression:)` | `Json.StreamProducer<Value>(broadcast:track:)` |
> | `subscribeJsonSnapshot(name:as:compression:)` | `Json.SnapshotConsumer<Value>(broadcast:name:priority:delay:)` |
> | `subscribeJsonStream(name:as:compression:)` | `Json.StreamConsumer<Value>(track: try await broadcast.subscribeTrack(name:))` |
>
> - `compression:` is gone from both sides: publish the track with `TrackInfo(compression: .deflate())`, and a consumer reads it with no option of its own.
> - `deltaRatio:` is `deltas: Bool` (default `true`): pass `deltas: false` where you passed `deltaRatio: 0`, and drop it otherwise. Publish the track with `TrackInfo(refresh: TrackRefresh(ratio: n))` so a joiner gets the value restated in a fresh group.
> - `update(_:)` and `append(_:)` require a `timestamp:` on the broadcast clock, read with `Media.CatalogProducer(broadcast:).now()`, and their track needs a timescale.
> - Consumers yield `Json.Timed<Value>` (`value`, `timestamp`) instead of the bare value.
> - The snapshot consumer subscribes to the track itself, at a zero `delay.max` and `priority` (default 0), and a refused subscription throws from the first read. `next()` yields each state in order, skipping every group a newer one supersedes; call `latest()` for the newest.
>
> ### Additive
>
> No migration: `GroupProducer.ready(size:)` (await before each `writeFrame` so the fastest reader paces the writer), `GroupProducer.finish(at:)`, `TrackProducer.largest()`, `TrackConsumer.refresh()`, `BroadcastConsumer.closed()` and `subscribeMeta(name:subscription:)`, `Session.tokens()`, `grants()`, `credential(_:)`, `viewers()`, `Route.setAuth(_:)`, `Request.peerImplementation`, `MoqError.retry`, `Media.Timebase`, `Json.WindowProducer` / `WindowConsumer`, `Audio.Encoder`, `Video.Encoder`, `Audio.Producer.requested` / `Video.Producer.requested`, `RateControl`, and `versions()`.

### Missing notes

None beyond the replacement above.

### Auto-trait changes

None: api-diff does not cover the Swift wrapper, and every public class still declares `Sendable`.

### Disposition

- Covered by the replacement section above: #9965, #9979, #9970, #9923, #9920, #9848, #9800, #9847, #9719, #9553, #9720, #9686, #9529, #9359, #9265, #9190, #9129, #9151, #9054, #9038, #9002, #8915, #8948, #8954, #8907, #8638, #8478, #8366, #8370, #8292, #8303, #8088, #8121, #8017, #7806, #7678, #7736, #7847, #7729, #7090, #7752, #7691, #7697, #7597, #7489, #7484, #6946, #7311, #7403, #7036, #7266, #7077, #7193, #7046, #7044, #6923, #6648, #6752, #6751, #6781, #6745, #6740, #6720, #6660, #6171, #6595, #6436, #6487, #6432, #6410, #6473, #6168, #6054, #6142, #6250, #6244, #5678, #5677, #5930, #5907, #5919, #5732, #5845, #5834, #5694, #5560, #5356, #5146, #5261, #4519, #4661, #4915, #4917, #4266, #4152, #4094
- No note needed: #9876 (Swift 0.5 had no keep-alive knob; `QuicConfig` is new and the replacement states the final fields), #9807 (catalog `identity` added and removed on main), #9550 (`abortUnwanted` never released; `requested` producers are additive), #9409 (bindings docs only; `Delay` keeps its shape), #9251 (`Grant` is new since 0.5; tokens need no rewrite), #9196 (net hole wait is `delay.max`, as 0.5's `maxAgeUs` was; stated in the `Delay` note), #8984 (overturned by PR 9196), #8941 (libmoq package rename, unpublished, no Swift surface), #8944 (`CongestionControl` is new since 0.5), #9029 (sockets never released), #8906 (`abortUnwanted` added then removed by PR 9550), #8897 (same), #8853 (0.5 had no `qlogSupported`), #8850 (`CongestionControl` new since 0.5), #8838 (route RTT added by PR 8458 and removed, never released), #8772 (sockets never released), #8516 (additive credentials), #8458 (reverted by PR 8838), #8444 (no Swift API; never released), #8375 (availability events reverted by PR 9151), #8372 (`Video.Encoder` is new since 0.5), #8266 (adds the `Compression` alias, additive), #8270 (`Audio.Encoder` is new since 0.5), #8063 (identity continuation on main-only routes), #8204 (anchors never released), #7670 (`skipGroups` additive), #8115 (sockets), #7883 (sockets; IETF start fix is behavior only), #7864 (audio `warmup` additive with a default; video warmup reverted by PR 8960), #7699 (`lower` is new since 0.5), #7753 (test-only; its guide edit is subsumed), #7029 (additive `setEnabled`, `lower`), #6994 (takeover event added then removed), #6834 (tokens and grants are new since 0.5), #6052 (moq-c package, no Swift surface), #6177 (tokens are new since 0.5), #6744 (removed `epochTime`, main-only), #6465 (anchor `frame` never released), #6517 (`Preset` alias main-only), #6109 (no Swift surface), #6624 (guide alignment only), #6597 (additive JSON window), #6091 (docs; checksum only), #5926 (`CongestionControl` new since 0.5), #5559 (additive `Media.Timebase`), #4916 (`.live` never released), #4384 (event renames on main, superseded), #4288 (moq-c package rename), #4032 (moq-net only)

## swift/ffi (MoqFFI 0.4.28 -> 0.22)

Published as moq-dev/moq-swift-ffi, versioned with the moq-ffi crate (`0.4.28` on `release`).

### Corrections to `## Unreleased`

- "Separate datagram tracks": `append` / `insert` were replaced by `write` in #9965, and `MoqDatagram` lost `sequence`. Replace with:
  > ### Separate datagram tracks
  >
  > Generated bindings expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through `MoqBroadcastProducer.createDatagrams(name:info:)` and `MoqBroadcastConsumer.datagrams(name:)`, write with `MoqDatagramProducer.write(datagram:)`, and read with `recv()`; `MoqTrackProducer.appendDatagram` and `MoqTrackConsumer.recvDatagram` are removed. `MoqDatagram` is `{timestamp, payload}` with no `sequence`, keyed by its timestamp, so give each datagram on a track a unique one. Demand is aggregate subscriber priority (`priority()` / `priorityChanged(last:)`), and the broadcast request handler has a separate `datagrams()` queue.

### Disposition

- Covered by `## Unreleased`: #7847 (with the correction above), #6432, #6410, #6473, #6244, #6487 (all through "Follow the core API migration guide", which defers to `rs/moq-ffi/MIGRATE.md`)
- No note needed: #8941 (libmoq package rename, unpublished, MoqFFI unaffected), #4288 (moq-c package rename, MoqFFI unaffected), #6624 (guide alignment only), #6091 (docs; checksum only)

## go/wrapper (moq.dev/moq 0.7 -> 0.22)

Published: `v0.7.28` (tag on moq-dev/moq-go; `origin/release:go/wrapper/VERSION` is `0.7`, CI derives the patch). The guide already has `## 0.5 -> 0.7`, so the cut's section is `## 0.7 -> 0.22`.

### Corrections to `## Unreleased`

The section is layered main-only history, and most of its 55 entries describe intermediate API no release had or that a later PR overturned: `RoutePrefix` (now `Claim`, #8292), `Publication` / `AnnounceRoute` / `BroadcastPrepared` (#7044, #6473, #5678, all replaced by #7806), `Instance` (now `Identity`, #9720) and catalog `Instance` (#9807), `Captures` (#9800), video `Warmup` (#8960), `Append`/`Insert` datagrams (#9965), `AnchorAbsolute` / `AnchorRelative` / `AnchorTime` (#9190, #9265 removed anchors), `Wanted()` returning a group (#9054 made it `bool`), `CongestionControlNone` (#8850/#8944), `WithQUICKeylog` / `WithServerQUICKeylog` and `WithConsumeOrigin` (#6507, #9920), `Session.Connects()` (it is `State().Connects`), `MinUnstated` (`Delay.Min` is a pointer), `media.ContainerFormatCmaf` (removed by #6449), `moq.dev/moq/flate` and JSON `Compression` options (the flate package never shipped in Go 0.7), `video.Keyframe` (#8121), `Timed.Timestamp *time.Duration` (#6946), `TimestampUs()` on decoded frames (#6946), sockets (#9029, #8772), and the announce event history (#4266, #4384, #4916, #6994, #8375, #9151, #7678). Per-entry corrections are unworkable, so replace everything between `## Unreleased` and `## 0.5 -> 0.7` with the section below. It states the net change from `origin/release:go/wrapper` (v0.7) to HEAD, verified against both sources and the moq-ffi records each alias exposes.

Dropped outright (no release had them, or a later PR reversed them): "Socket sessions" (#9029, #8772; `GroupProducer.Ready` is kept below as additive), "Catalog renditions carry their warmup" video half (#8960), "Separate datagram tracks" `Append`/`Insert` (#9965), "Viewer targets are bounded" (`Viewers` is new since 0.7), "`media.VideoInit.Lower` is a `media.Producer`" and "`media.VideoInit` is a struct" (`Lower` and `media` are new since 0.7), "Announcement captures are required" (#9800), "Compression moves to the track" flate half, "`Announce` takes an `AnnounceRoute`", "Catalog references carry their instance" instance half (#9807), "Rebuild the matching raw bindings" (checksum only), "`TrackInfo` gains `Compression`", "Anchors can name a time" (#9265), "Track demand reports the wanted group" (#9054), "`CongestionControl` gained `CongestionControlNone`" (#8944), "`Following.Available` waits for the next publisher instance" (#7678), "Announcements are events with a restart" (#7678, #9151), "Subscriber staleness is `MaxDelay`" (#7697), "Timestamps are optional" (#6946, #8638 made them required records), "Durations are `time.Duration`" frame half (#6946), "`Stalled` is `Enabled`" pointer detail, "Routes have one cost" (`Route` is now `RouteInfo`).

Replace with:

> ### `Dial` takes a `ClientConfig`
>
> `Dial(ctx, url, opts ...ClientOption)` is `Dial(ctx, url, moq.ClientConfig{...})`. Every `With*` client option and `ClientOption` are gone; the zero `ClientConfig` dials with the native defaults, and a value the native side cannot use fails `Dial` with `ErrConfig`, a bad bind address included.
>
> | 0.7 | 0.22 |
> | --- | --- |
> | `WithTLSVerify(false)` | `TLS: moq.ClientTLS{Insecure: true}` |
> | `WithTLSRoots(p...)`, `WithTLSSystemRoots(b)`, `WithTLSFingerprints(f...)` | `ClientTLS{Roots, SystemRoots: &b, Fingerprints}` |
> | `WithClientTLSCert(p)`, `WithClientTLSKey(p)` | `ClientTLS{Cert, Key}` |
> | `WithBind(addr)` | `Bind: addr` |
> | `WithQUICMaxStreams(n)` | `QUIC: moq.QUICConfig{MaxStreams: n}` |
> | `WithWebSocketEnabled(b)`, `WithWebSocketDelay(d)` | `WebSocket: moq.WebSocketConfig{Enabled: &b, Delay: &d}` |
> | `WithPublishOrigin(o)`, `WithSubscribeOrigin(o)` | `Publish: o`, `Consume: o` |
> | `WithReconnect(false)` | `Once: true` |
> | `WithBackoff(b)` | `Backoff: b` |
>
> `Backoff.Initial`, `Max`, and `Timeout` are `*time.Duration`. Nil keeps the default, and zero now means zero: an `Initial` or `Max` of 0 retries at once, and a `Timeout` of 0 gives up at the first failure. `RetryForever` is gone: leave `Timeout` nil, since the default no longer gives up (0.7 gave up after 10s; set `Timeout` to keep a bound). `MaxUnlimited` lifts the cap on the delay.
>
> `SSLKEYLOGFILE` alone no longer writes TLS session secrets: set `QUICConfig.Keylog` as well, and without `SSLKEYLOGFILE` the dial or listen fails. A zero `Timeout`, `QUIC.IdleTimeout`, or `QUIC.PingInterval` is refused: set `TimeoutUnlimited`, `QUICConfig.IdleTimeoutUnlimited`, or leave `PingInterval` nil.
>
> ```go
> client, err := moq.Dial(ctx, url, moq.ClientConfig{TLS: moq.ClientTLS{Insecure: true}, Once: true})
> ```
>
> ### Servers isolate sessions and accept with their origins
>
> - `WithServerSubscribeOrigin` is `WithServerConsumeOrigin`. With neither origin option, each session gets its own origins instead of sharing one: pass `WithServerPublishOrigin(o)`, and the same `o` to `WithServerConsumeOrigin` to share.
> - `Server.CreateBroadcast` and `ErrNoPublishOrigin` are gone: route on the origin you passed, `o.Route(path, moq.RouteOptions{})`.
> - `Server.Requests(ctx)` is `All(ctx)`.
> - `Request.SetPublish` / `SetConsume` are arguments: `Accept(ctx, publish, consume)`, where nil inherits the server's origin.
> - `Request.Reject(ctx, code)` takes an application code only; 401 and 403 no longer mean unauthorized. Call `RejectUnauthorized(ctx)`.
> - QUIC tuning and keylog go through `WithServerQUIC(moq.QUICConfig{...})`.
>
> ### `Dial` fails fast, and sessions report a state
>
> `Dial` still returns once the session is established, but the first dial is never retried: it returns that dial's error, or the relay's refusal of the credential (`IsAuth`), so a client started before its relay is reachable calls `Dial` again. A session counts as established once the peer accepts its credential (on moq-lite 03/04, which never answer, once it stays up 1s). `Backoff` paces only redials of an established session.
>
> - `Session.Status(ctx)` and the `StatusConnected` / `StatusDisconnected` / `StatusMigrating` constants are `State()` and `StateChanged(ctx, state.Revision)`, returning a `ConnectionState` (`Revision`, `Connects`, `Phase`). Type-switch on `Phase`: `ConnectionPhaseConnecting{Failure}`, `ConnectionPhaseConnected{Version}`, `ConnectionPhaseDisconnected{Failure}`, `ConnectionPhaseMigrating{Version, Failure}`, `ConnectionPhaseClosed{Failure}`. Cancelling a state wait cancels only that wait.
> - `Session.Epoch()` is `State().Connects`.
> - `Session.Shutdown()` now requests a draining close instead of cancelling. `Session.Drain(ctx)` is gone: call `Shutdown()`, then `Closed(ctx)` to wait for the drain and receive delivery failures. `Cancel(0)` closes at once, as `Shutdown()` did. `Client.Close()` waits for the drain and returns its error.
> - `Session.Bandwidth()` is `Allocator()` (see `Allocator` below).
> - `Session.Stats()` returns the wrapper's `ConnectionStats`: `RttUs` is `RTT *time.Duration`, and `EstimatedRecvRateBps` is gone. Hold the `*BandwidthConsumer` that `Session.RecvBandwidth()` returns (nil when the version has no PROBE), read `Rate()` or wait with `RateChanged(ctx)`, and `Cancel()` it to stop probing.
>
> ### Errors
>
> - `IsAuthError` is `IsAuth`, which also matches an expired or malformed token, an `Unauthorized` or `Expired` session close, and a track revocation.
> - `ProtocolError(err) (ffi.MoqProtocolError, bool)` is `ProtocolErrorOf(err) (moq.ProtocolError, bool)`; the struct keeps `Scope`, `Code`, `Kind`, and `Message`.
> - Errors that carried a positional string (`Transport`, `Internal`, `Connect`, ...) name it `Reason`: read `Reason` instead of `Field0`.
> - `ErrReject` (nothing produced it), `ErrInvalidRoute`, and `ErrNoPublishOrigin` are gone; `ErrInvalidPattern` is `ErrInvalidPrefix`. New: `ErrConfig`, `ErrDropped`, `ErrExpired`, `ErrInvalidIdentity`, `ErrOutOfRange`, `ErrUnsupportedCatalog`, and `ErrUnsupportedConfig`. Audio and video setup returns `ErrUnsupportedConfig` when no decoder accepts the rendition: try another one there. Audio and video errors wrapping a transport, container, or timestamp failure arrive as that failure (`ErrProtocol`, `ErrNotFound`, `ErrClosed`, `ErrTimeOverflow`, ...) instead of `ErrAudio` / `ErrVideo`.
> - `ProtocolKindKeyValueFormatting` is gone (compare `Code`), and `ProtocolKindSessionClosed` is gone: a track or group whose session closed returns `ErrClosed`. New kinds: `ProtocolKindControlTimeout`, `Expired`, `GroupTooLarge`, `MalformedAuthToken`, `Skip`, `TooManyRequests`, and `Unsupported`.
> - `TransportIroh` is gone; new: `TransportWebTransport` (`TransportQUIC` now means raw QUIC only), `TransportTLS` (a TLS stream link reports it instead of `TransportTCP`), and `TransportUnknown`.
> - A panic in a background task returns `ErrTask` with the panic message, and other objects keep running.
> - A call on a track, broadcast, or datagram request after `Accept` or `Reject` returns `ErrAlreadyResponded`.
>
> ### Publishing goes through a `Route`
>
> `OriginProducer.CreateBroadcast(path)` and `Client.CreateBroadcast(path)` are `Route(path, moq.RouteOptions{...})`, which returns a `*Route`; `Route.Broadcast()` is the producer. `BroadcastProducer.Announce(route)` and `Unannounce()` are `Route.Announce()` and `Withdraw()`, and re-pricing is `SetCost(cost)`. A route is announced at once unless `RouteOptions.Hidden`: set it, fill the catalog, then call `Announce()` to keep 0.7's create-then-announce order.
>
> Keep the `*Route` reachable while the broadcast should stay announced: `Cancel()`, or the collector reclaiming it, retracts it, while `BroadcastProducer.Close()` ends both.
>
> `moq.Route` (`Hops`, `Cost`, `Cold`) is split: what you announce is `RouteOptions{Hidden, Cost, Identity}`, building `Identity` with `moq.NewStableIdentity(id, epoch)`, and what announcements report is `RouteInfo{Cost, Identity, Available}`. The origin builds hop chains, and `Cold` is gone.
>
> ```go
> route, err := origin.Route("live/cam", moq.RouteOptions{Hidden: true})
> broadcast := route.Broadcast()
> // publish tracks and the catalog, then:
> err = route.Announce()
> ```
>
> ### Serving on demand
>
> - `OriginProducer.Dynamic(prefix, route)` is `Claim(prefix, moq.RouteOptions{...})`, returning a `*Claim`. `OriginDynamic.RequestedBroadcast(ctx)` is `Claim.Requested(ctx)` and `Requests(ctx)` is `All(ctx)`; `Update(route)` is `SetCost(cost)`. Ending `All`'s ctx retracts the claim.
> - `BroadcastRequest.Accept(broadcast)` is `BroadcastRequest.Route(moq.RouteOptions{...})`, which returns a `*Route` at the exact path to fill and announce, or `Serve(consumer)` to answer with a broadcast you already hold, without announcing it.
> - `Dynamic()` on `BroadcastProducer`, `TrackProducer`, and `TrackRequest` is `Requests()`. `BroadcastDynamic` is `BroadcastRequests` and `TrackDynamic` is `TrackRequests`; every `Requests(ctx)` iterator on them is `All(ctx)`.
> - `RequestedTrack(ctx)` returns `(nil, nil)` once the handler ends instead of an error.
> - `TrackRequest.Abort(code)` is `Reject(code)`.
> - `TrackRequests.RequestedGroup(ctx)` and `GroupRequest` are `RequestedFill(ctx)` and `Fill`: serve one by looping on `Fill.WantedChanged(ctx)` until it returns nil and calling `Accept(start)` for each group, so each write waits for its fastest reader. `GroupRequest.Sequence()` and `Priority()` are `Fill.Start()` (a `Position`), `End()`, and `Priority()`.
>
> ### Announcements and resolving
>
> - `AnnounceOptions.Filter` is gone, and a prefix with a leading, trailing, or doubled `/`, or any `*`, is refused: `"live/"` is `"live"`. To match a shape a prefix can't express, list the enclosing prefix and filter locally.
> - `AnnounceConsumer.Next` and `All` yield an `AnnounceEvent` instead of `*AnnounceUpdate`: `AnnounceEventPresent` when a path gains a route and `AnnounceEventAbsent` when it loses its last, each with an `Announce{Prefix, Route}`. `Active()` is the event type, and `Captures()` is gone. A path whose route or publisher changes stays present and is not reported again.
> - `RequestBroadcast(ctx, path)` is `Request(ctx, path, nil)`, `AnnouncedBroadcast(path)` is `Follow(path, nil)`, and `*AnnouncedBroadcast` is `*Following`, on `OriginConsumer` and `Client`. Pass an `*Identity` from `ParseIdentity` to refuse every other publisher. `Request` retries as covering routes change and fails as unroutable only once discovery has synced with none.
> - After the first call, `Following.Available` returns `(nil, nil)` once the path goes offline, or, when pinned to an identity, once another takes over; the next call waits for whatever serves it next. Check for nil, and hold `Follow` instead of requesting the path again when its publisher restarts.
> - On moq-lite, a client asks its relay about announcements only under paths something watches through `Announced`, `Request`, or `Follow`.
> - Publishing, serving, or requesting a path with a leading, trailing, or doubled `/` returns an error instead of collapsing it.
>
> ```go
> following, err := client.Follow("live/camera", nil)
> for {
> 	broadcast, err := following.Available(ctx)
> 	if err != nil {
> 		return err
> 	}
> 	if broadcast == nil {
> 		continue // offline until the next publisher
> 	}
> 	play(broadcast)
> }
> ```
>
> ### Tracks
>
> - `TrackInfo` is a struct of the wrapper's own. `Priority` is `int8`, higher first, and the zero value is the midpoint that 0.7 spelled `127`: subtract 128 from an old value (255 becomes 127, 0 becomes -128). `MaxAgeUs *uint64` is `MaxAge time.Duration`, and zero now serves only the live edge: set `MaxAgeUnlimited` where nil meant no limit. A nil `Timescale` now publishes untimed instead of microseconds: set `Timescale: &micros` (1000000) to keep 0.7's default. `Compression` (`moq.DeflateCompression()`) and `Refresh` are new.
> - `Subscription` is a struct of the wrapper's own: `Priority`, `MaxAgeUs`, `GroupStart`, and `GroupEnd` are `Delay` and `Ranges`. `MaxAgeUs` (in microseconds, zero skipping at once) is `Delay.Max` (a `time.Duration`); `Delay.MaxUnlimited` sets no subscriber limit, and `Delay.Min` (a `*time.Duration`) is the playout delay where a live join starts. `Priority` (now `int8`, 0 the midpoint) and an optional `Order` move to each `Range`. `GroupStart` / `GroupEnd` are `Range.Start` / `End`, `*moq.Timestamp` values naming the group that contains that time, both inclusive: pass a group's first frame time (`moq.Unscaled(key)` on an untimed track) instead of a sequence number, and drop a range whose old exclusive end was 0. The zero `Subscription{}` equals `DefaultSubscription()`. A subscription reads only the groups its ranges cover.
> - `FetchGroupOptions.Priority` is `int8`.
> - `TrackProducer.Name()`, `Used`, and `Unused` are gone; read the name from the request or your own state, and watch `Demand()`.
> - `TrackDemand.IsUsed`, `Used`, and `Unused` are `Wanted() bool` and `WantedChanged(ctx) (bool, error)`; a publisher that refreshed on a join awaits `Refresh(ctx)`.
> - `TrackConsumer.Info()` returns only the `TrackInfo`, and `Update(subscription)` returns an error.
> - `TrackConsumer.RecvGroup` and `GroupsAsArrived` hand out groups already held in the subscription's order, newest first by default; 0.7 gave them in arrival order. Ask `Order: &asc` on the range, or read `Groups` / `NextGroup`, for oldest first.
> - Reads skip past a group that failed for any reason, a publisher's group abort included, instead of ending the track.
> - A track whose producer is released without `Finish` or `Abort` ends its readers with `ErrDropped`; closing the broadcast still ends its open tracks `Unroutable`. A finished track stays listed, with its rendition and demand, until its broadcast closes.
> - `BroadcastProducer.Finish()` is gone: call `Close()`, or `media.CatalogProducer.Finish()` to end the content first.
>
> ### Groups, frames, and timestamps
>
> Groups are keyed by their first frame's timestamp, not a sequence number, and every timestamp is an exact `moq.Timestamp{Value, Scale}` (`TimestampFromDuration`, `TimestampToDuration`, `TimestampFromScale`, and `Unscaled(key)` for an untimed track).
>
> - `Frame.TimestampUs uint64` is `Timestamp moq.Timestamp`, required on every write: on an untimed track pass `moq.Unscaled(key)`. A write to a timed track is refused when a group's first frame rewinds behind a lower group or passes a higher one (`TimestampMismatch`), and past `2^61 - 1` microseconds (`ErrTimeOverflow`).
> - `TrackProducer.AppendGroup()` is `AppendGroup(frame)`, and `CreateGroup(sequence)` is `CreateGroup(frame)`: the group starts at that first frame's timestamp, and a start at or before a held group is refused.
> - `Sequence()` on `GroupConsumer`, `GroupProducer`, and `media.GroupConsumer` is `Start()`, and `TrackProducer.FinishAt(finalSequence)` takes the final group's start. `BroadcastConsumer.FetchGroup(ctx, name, sequence, opts)` takes the group's start.
> - `GroupConsumer.Frames(ctx)` is `All(ctx)`.
>
> ### Datagrams are their own tracks
>
> `TrackProducer.AppendDatagram`, `TrackConsumer.RecvDatagram`, and `TrackConsumer.Datagrams` are gone. Create a datagram track with `BroadcastProducer.CreateDatagrams(name, &moq.DatagramInfo{...})` and write each with `DatagramProducer.Write(moq.Datagram{Timestamp, Payload})`; read with `BroadcastConsumer.Datagrams(name)` and `DatagramConsumer.Recv(ctx)` or `All(ctx)`. `Datagram.Sequence` is gone: a datagram is keyed by its timestamp, so give each one on a track a unique timestamp. Serve on-demand datagram tracks through `BroadcastRequests.Datagrams()`.
>
> ### `Allocator`
>
> `Bandwidth` is `Allocator`, and `Reserve(track, maxBps) (*Reservation, error)` is `Reserve(track.Demand(), maxBps) *Reservation`. `Reservation.Grant()` is `Rate()`.
>
> ### Media lives in `moq.dev/moq/media`
>
> The root media API moves to `moq.dev/moq/media`, and format constants become constructors returning a pointer:
>
> | 0.7 | 0.22 |
> | --- | --- |
> | `BroadcastProducer.PublishAudio(format, init, opts...)` | `media.NewAudioTrackProducer(broadcast, media.Named{Name: &name}, media.AudioInit{Format, Data, Label})` |
> | `PublishVideo(format, init, opts...)` | `media.NewVideoTrackProducer(broadcast, target, media.VideoInit{Format, Data, Label, Hint})` |
> | `PublishAudioOnTrack` / `PublishVideoOnTrack(request, ...)` | the same with `media.Requested{Request: request}` |
> | `PublishVideoStream(format, opts...)` | `media.NewVideoTrackStreamProducer(broadcast, target, init)` |
> | `PublishContainer(format, init)`, `PublishContainerStream(format)` | `media.NewContainerProducer(broadcast, media.ContainerInit{Format, Data})`, with empty `Data` for a byte stream |
> | `SetCatalogSection(name, json)`, `RemoveCatalogSection`, `SetVideoProperties` | `media.NewCatalogProducer(broadcast)`, then `SetSection(name, value)`, `RemoveSection`, `SetVideoProperties` |
> | `BroadcastConsumer.Catalog(ctx)`, `SubscribeCatalog(ctx)` | `media.CatalogSnapshot(ctx, broadcast)`, `media.NewCatalogConsumer(ctx, broadcast, 0)` |
> | `SubscribeMedia(ctx, name, container, sub)` | `media.NewTrackConsumer(ctx, broadcast, media.TrackConfig{Rendition, Subscription})` |
> | `FetchMediaGroup(ctx, name, sequence, container, opts)` | `media.FetchGroup(ctx, broadcast, media.GroupConfig{Rendition, Start, Options})` |
> | `Resolve(ctx, reference)` | `media.Resolve(ctx, broadcast, rendition)` |
> | `AudioFormatOpus`, `VideoFormatAvc3`, `VideoFormatHev1`, `ContainerFormatFmp4`, ... | `media.OpusAudioFormat()`, `media.H264VideoFormat()`, `media.H265VideoFormat()`, `media.Fmp4ContainerFormat()`, ... |
> | `LegacyContainer()`, `CmafContainer(init)`, `LocContainer()` | `media.LegacyContainer()`, `CmafContainer(init)`, `LocContainer()`, plus `RawContainer()` and `CtsContainer()` |
> | `Catalog`, `Video`, `Audio`, `VideoHint`, `VideoProperties`, `Dimensions`, `MediaFrame` | `media.Catalog`, `media.Video`, ... |
> | `MediaProducer`, `MediaStreamProducer`, `MediaConsumer`, `MediaGroupConsumer` | `media.TrackProducer`, `TrackStreamProducer`, `TrackConsumer`, `GroupConsumer` |
>
> - `media.TrackConfig` and `media.GroupConfig` take a `Rendition` (`media.VideoRendition(id, video)` or `media.AudioRendition(id, audio)`) and follow its `Broadcast` reference themselves; resolving a reference waits for a sibling nothing announces yet, so bound it with ctx.
> - `media.TrackConsumer.Next` returns a `media.Read`: `ReadFrame{Frame}`, `ReadGap` (lost media), or `ReadEnd` (the publisher stopped), and nil at the end. `Frames(ctx)` is `All(ctx)`, as for `CatalogConsumer.Updates` and `media.GroupConsumer.Frames`.
> - Producers drop `Name`, `Used`, `Unused`, `Seek`, and `Flush`; watch `Demand()`, and write the next frame at its timestamp to start a group there.
> - A fMP4 import now publishes one Legacy frame per sample; there is no CMAF passthrough format; republish CMAF with `moq import fmp4 --cmaf`.
> - `media.Video.Stalled` is `Enabled` with the meaning inverted. `Video` and `Audio` gain `Track`, `Enabled`, and video `Preference` (higher is preferred); `Audio` gains `Jitter` and `Warmup`. `Catalog` gains `Timestamp`. Update unkeyed literals.
> - A `media.Container` switch needs cases for `ContainerRaw`, `ContainerCts`, and `ContainerUnknown` (skip an unknown one; subscribing fails with `ErrUnsupportedConfig`).
> - A catalog that needs a newer reader fails with `ErrUnsupportedCatalog`.
>
> ### Audio lives in `moq.dev/moq/audio`
>
> - `BroadcastProducer.EncodeAudio(name, input, output, bandwidth)` is `audio.NewProducer(catalog, audio.ProducerOptions{Input, Output, Track: &name, Bandwidth})`, where `catalog` comes from `media.NewCatalogProducer`. `ResetEpoch()` is `Reanchor()`, `Name`, `Used`, and `Unused` are gone, and `Close()` releases it.
> - `AudioEncoderOutput.FrameDurationUs` is `audio.EncoderOutput.FrameDuration time.Duration` (zero takes the codec's own frame). `AudioFrame.TimestampUs` is `audio.Frame.Timestamp moq.Timestamp`.
> - `BroadcastConsumer.DecodeAudio(ctx, name, catalogAudio, output)` is `audio.Subscribe(ctx, broadcast, id, rendition, output)`. `AudioDecoderOutput.MaxAgeUs` is `audio.DecoderOutput.Delay moq.Delay`; `Estimate` and `Start` are new.
> - `audio.Consumer.Next` returns an `audio.Read` (`ReadFrame{Frame}`, `ReadGap`, `ReadEnd`) instead of a frame, and `Frames(ctx)` is `All(ctx)`.
> - `OpusAudioCodec()` / `AacAudioCodec()` are `audio.OpusCodec()` / `audio.AacCodec()`, and `AudioSampleFormat*` is `audio.SampleFormat*`.
>
> ### Video lives in `moq.dev/moq/video`
>
> - `BroadcastProducer.EncodeVideo(input, output, bandwidth)` is `video.NewProducer(ctx, catalog, video.ProducerOptions{Input, Output, Track, Bandwidth})`. `Write`, `Cut`, `SetBitrate`, and `Finish` take a ctx and return `ErrBusy` while another call is in flight; drop a frame that arrives then. `Name`, `Used`, and `Unused` are gone, and `Close()` releases it.
> - `VideoEncoderInput.Framerate` is an exact `video.FrameRate{Numerator, Denominator}`.
> - `VideoEncoderOutput` loses `Track` (now `ProducerOptions.Track`) and `Gop` (now `Join *time.Duration`, a zero refused), and `Kind` is `Backend`: `HardwareEncoder()`, `SoftwareEncoder()`, and `NamedEncoder(name)` are `video.HardwareEncoder()`, ... returning a `video.EncoderBackend`; `AutoEncoder()` and the `VideoEncoderKind*` aliases are gone, so leave `Backend` nil for automatic selection. `video.EncoderOutput` is now a wrapper struct rather than the raw FFI record.
> - `VideoCodecH264` / `H265` are `video.H264Codec()` / `H265Codec()`, and `VideoPixelFormatRgba` / `I420` are `video.RgbaPixelFormat()` / `I420PixelFormat()`. `VideoFrame.TimestampUs` is `video.Frame.Timestamp`.
> - `BroadcastConsumer.DecodeVideo(ctx, name, catalogVideo, output)` is `video.Subscribe(ctx, broadcast, id, rendition, output)`. `VideoDecoderOutput.MaxAgeUs` is `Delay moq.Delay`, and `Format` is gone: set `Surface: true` to keep the decoder's native surface.
> - `video.Consumer.Next` returns a `video.Read`; a `ReadFrame` holds a `*video.DecodedFrame` with `Timestamp()`, `Width()`, `Height()`, `Pixels(format)`, `Surface()`, and `Close()` instead of `VideoDecodedFrame`'s fields. Call `Pixels(video.RgbaPixelFormat())` instead of reading `Data`, and `Close()` the frame when done.
>
> ### JSON lives in `moq.dev/moq/json`
>
> - `PublishJSONSnapshot(name, opts)` is `json.NewSnapshotProducer(broadcast, track, json.SnapshotOptions{...})` over a track from `PublishTrack`, and `PublishJSONStream(name, opts)` is `json.NewStreamProducer(broadcast, track)`. The track needs a `Timescale`.
> - `JSONSnapshotOptions.DeltaRatio` and `DefaultDeltaRatio` are `SnapshotOptions.Deltas *bool`: set it to false where `DeltaRatio` was 0, and publish the track with a `Refresh` ratio so a joiner gets the value restated.
> - The `Compression` options are gone: publish the track with `TrackInfo{Compression: moq.DeflateCompression()}`; consumers read a compressed track with no option of their own.
> - `Update(value)` and `Append(value)` take a `moq.Timestamp` on the broadcast clock: `media.CatalogProducer.Now()`.
> - `SubscribeJSONSnapshot(ctx, name, opts)` is `json.NewSnapshotConsumer(broadcast, name, json.SnapshotConsumerOptions{Priority, Delay})`, which subscribes itself at a zero delay; `Next` skips every state a newer one supersedes, and `Latest(ctx)` returns the newest. `SubscribeJSONStream(ctx, name, opts)` is `json.NewStreamConsumer(track)` over `SubscribeTrack`.
> - `Next` returns `*json.Timed{Value, Timestamp}` instead of `*json.RawMessage`, and `Values(ctx)` is `All(ctx)`.
>
> ### Additive
>
> No migration: `GroupProducer.Ready(ctx, size)` (call before each `WriteFrame` so the fastest reader paces the writer), `GroupProducer.FinishAt`, `TrackProducer.SkipGroups`, `Largest()`, `Close()`, `TrackConsumer.Refresh`, `BroadcastConsumer.Closed` and `SubscribeMeta`, `Session.Tokens()`, `Grants()`, `Credential(token)`, `Viewers()`, `Route.SetAuth`, `Request.PeerImplementation`, `RetryOf`, `NewRateControl`, `media.NewTimebase`, `media.TrackProducer.SetEnabled`, `json.NewWindowProducer` / `NewWindowConsumer`, `audio.NewEncoder`, `video.NewEncoder`, `audio.NewRequestedProducer` / `video.NewRequestedProducer`, `QUICConfig`'s other fields, and `Versions()`.

### Missing notes

None beyond the replacement above.

### Auto-trait changes

None: api-diff does not cover the Go wrapper.

### Disposition

- Covered by the replacement section above: #9965, #9979, #9970, #9923, #9920, #9848, #9800, #9847, #9719, #9553, #9720, #9529, #9359, #9265, #9190, #9129, #9151, #9054, #9038, #9002, #8955, #8928, #8915, #8948, #8954, #8907, #8638, #8478, #8391, #8366, #8370, #8293, #8292, #8303, #8270, #8264, #8088, #8121, #8017, #7806, #7678, #7736, #7864, #7847, #7729, #7752, #7691, #7697, #7597, #7489, #7484, #7345, #6946, #7311, #7036, #7266, #7077, #7193, #7046, #7044, #6923, #6648, #6752, #6751, #6745, #6740, #6720, #6660, #6449, #6171, #6595, #6507, #6436, #6487, #6432, #6410, #6473, #6168, #6054, #6142, #6250, #6244, #5678, #5677, #5930, #5907, #5919, #5732, #5806, #5845, #5834, #5694, #5562, #5560, #5356, #5146, #5261, #4519, #4661, #4915, #4822, #4917, #4180, #4266, #4152, #4094, 97575f00 (decoded-frame surface)
- No note needed: #9876 (Go 0.7 had no keep-alive knob; `QUICConfig.PingInterval` is new), #9807 (catalog `identity` added and removed on main), #9550 (`AbortUnwanted` never released; `Close()` and `NewRequestedProducer` are additive), #9686 (`FinishAt`/`SkipGroups` additive; lite-07 wire only), #9409 (docs only; `Delay` keeps its shape), #9251 (`Grant` is new since 0.7; tokens need no rewrite), #9196 (net hole wait is `Delay.Max`, stated in the Tracks note), #8984 (overturned by PR 9196), #8941 (libmoq package rename, no Go surface), #8944 (`CongestionControl` is new since 0.7), #9029 (sockets never released), #8906 and #8897 (`AbortUnwanted` added then removed by PR 9550), #8960 (video warmup added and removed on main), #8853 (Go 0.7 had no `QlogSupported`), #8850 (`CongestionControl` new since 0.7), #8838 and #8458 (route RTT added and removed on main), #8772 (sockets), #8516 (additive credentials), #8444 (no Go API; never released), #8375 (availability events reverted by PR 9151), #8372 (`video.Encoder` new since 0.7), #8265 (main-only `Option` fields; final shapes stated above), #8266 (additive `Compression` alias), #8063 (identity continuation on main-only routes), #8204 (anchors never released), #7670 (`SkipGroups` additive), #8115 (sockets), #7951 (`ConnectionStats.DatagramsUnrouted` additive), #7883 (sockets; IETF start fix is behavior only), #7090 (`Viewers` new since 0.7), #7699 (`Lower` new since 0.7), #7753 (test-only), #7029 (additive `SetEnabled`, `Lower`), #7449 (keep-alive interval config new since 0.7), #6994 (takeover event added then removed), #6966 (session error names reverted by PR 8955; net stated in Errors), #6834 (tokens and grants new since 0.7), #6781 (rate control additive), #6052 (moq-c package, no Go surface), #6177 (tokens new since 0.7), #6744 (main-only exports), #6465 (anchor `frame` never released), #6517 (main-only `Preset`), #6109 (no Go surface), #6624 (guide alignment only), #6519 (ranges refuse empty spans; main-only anchors), #6597 (additive JSON window), #6091 (docs; checksum only), #5926 (`CongestionControl` new since 0.7), #5871 (moq-quic `Limits`, no Go surface), #5559 (additive `media.NewTimebase`), #4916 (`Live` marker never released), #4384 (event renames on main, superseded), #4288 (moq-c package rename)

## go/ffi (moq.dev/moq-ffi, moq-ffi 0.4.28 -> 0.22)

Published through moq-dev/moq-go-ffi at the moq-ffi crate's version (`0.4.28` on `release`). `origin/release` had no `go/ffi/MIGRATE.md`; the guide is new on main and defers generated API to `rs/moq-ffi/MIGRATE.md`.

### Corrections to `## Unreleased`

- "Separate datagram tracks": `append` / `insert` were replaced by `Write` in #9965, and `MoqDatagram` lost `Sequence`. Replace with:
  > ### Separate datagram tracks
  >
  > Generated bindings expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through `MoqBroadcastProducer.CreateDatagrams(name, info)` and `MoqBroadcastConsumer.Datagrams(name)`, write with `MoqDatagramProducer.Write(datagram)`, and read with `Recv()`; `MoqTrackProducer.AppendDatagram` and `MoqTrackConsumer.RecvDatagram` are removed. `MoqDatagram` is `{Timestamp, Payload}` with no `Sequence`, keyed by its timestamp, so give each datagram on a track a unique one. Demand is aggregate subscriber priority, and the broadcast request handler has a separate `Datagrams()` queue. Regenerate and rebuild native bindings together with your wrapper.

### Missing notes

#### `IsAuthError` is `IsAuth` ([#9920](https://github.com/moq-dev/moq/pull/9920))

The hand-written `moq.IsAuthError(err)` is `moq.IsAuth(err)`. Besides `Unauthorized` and `Forbidden`, it now matches an expired or malformed token, a protocol `Unauthorized` or `Expired` session close, and a track revocation.

### Disposition

- Covered by `## Unreleased`: #7847 (with the correction above), #6432, #6410, #6473, #6142, #6244, #6487 (through "Follow the core API migration guide")
- Covered by the Missing notes above: #9920
- No note needed: #8941 (libmoq package rename, unpublished, moq-ffi Go module unaffected), #4288 (moq-c package rename), #6624 (guide alignment only), #6091 (docs; checksum only)

## dart/moq (moq 0.1.1 -> 0.2)

Published: `0.1.1` (tag `moq-dart-v0.1.1`, pub.dev; `origin/release:dart/moq/pubspec.yaml`). HEAD's pubspec reads `0.1.0`, behind the published `0.1.1`. `dart/moq` is exempt from the shared minor (`RELEASE.md` Versions, `version.json` `exemptions.dart`), so the candidate is its next experimental minor, `0.2.0`, and the cut's section is `## 0.1 -> 0.2`. The guide has no earlier version section; 0.1.0 was the first release, so nothing older needs a note.

### Corrections to `## Unreleased`

0.1 was a thin facade (`Moq`, `Server`, `ConnectOptions`, `ListenOptions`, `AnnounceOptions`, the unprefixed aliases, and Duration getters) that re-exported all of `package:moq_ffi`, so every generated change between moq\_ffi 0.4.28 and 0.22 also breaks a 0.1 user. The Unreleased section is layered main-only history, and most of its 50 entries describe API no release had or that a later PR overturned: `routePrefix` (now `claim`, #8292), `Publication` / `AnnounceRoute` / `BroadcastPrepared` (#7044, #6473, #5678, replaced by #7806), `instance` (now `identity`, #9720) and catalog `instance` (#9807), `captures` (#9800), video `warmup` (#8960), datagram `append` / `insert` (#9965), anchors (#9190, #9265), `wanted()` returning a group (#9054), `CongestionControl.none` (#8850, #8944), `maxAgeUnlimited` (#8948), `Value.timestampUs` (#6946), `ContainerFormat.cmaf` (#6449), `package:moq/flate.dart` (never released in Dart), sockets (#9029, #8772), the announce event history (#4266, #4384, #4916, #6994, #8375, #9151, #7678), and "Timestamps are optional" (#6946, #8638). Per-entry corrections are unworkable, so replace the whole `## Unreleased` section with the section below. It states the net change from `origin/release:dart/moq/lib` plus the generated `origin/release:dart/moq_ffi/lib/src/moq.dart` it re-exported, to HEAD.

Dropped outright (no release had them, or a later PR reversed them): "Socket sessions" (#9029, #8772; `GroupProducer.ready` is kept below as additive), "Catalog renditions carry their warmup" video half (#8960), "Separate datagram tracks" `append` / `insert` (#9965), "Authored tracks default to a zero max age" `maxAgeUnlimited` (#8948), "Viewer targets are bounded" (`Viewers` is new since 0.1; the new exception is kept), "`VideoInit.lower` takes either producer kind" (`lower` is new since 0.1), "Announcement captures are required" (#9800), "Compression moves to the track" flate half, "`announce` takes an `AnnounceRoute`", "Catalog references carry their instance" instance half (#9807), "Rebuild the matching raw bindings" (checksum only), "Anchors can name a time" (#9265), "Track demand reports the wanted group" (#9054), "`CongestionControl` gained `none`" (#8944), "`Following.available()` waits for the next publisher instance" (#7678), "Announcements are events with a restart" (#7678, #9151), "Subscriber staleness is `maxDelay`" (#7697), "Timestamps are optional" (#6946, #8638), "Decoders read gaps and ends" and "Exact encoder rates and publication options" (Dart 0.1 had no audio or video codecs), "`Transport.iroh` is removed" (merged into Errors below).

Replace with:

> ### `package:moq/moq.dart` exports its own names
>
> `package:moq/moq.dart` no longer re-exports `package:moq_ffi`. Use the unprefixed aliases (`OriginProducer`, not `MoqOriginProducer`), import codecs from `package:moq/audio.dart` and `package:moq/video.dart`, catalogs and containers from `package:moq/media.dart`, and JSON tracks from `package:moq/json.dart`, and import raw config records (`MoqClientConfig`, `MoqServerConfig`, ...) from `package:moq_ffi` directly. `MoqRoute`, `MoqServer`, and the exception classes keep their generated names. `moqLogLevel(level:)` is `logLevel(level)`. `Retry` collides with `package:test`'s; hide one in tests that import both.
>
> The duration extensions (`ConnectionStatsDuration`, `BackoffDuration`, `SubscriptionDuration`, `TrackInfoDuration`, `FrameDuration`, `MediaFrameDuration`, `DatagramDuration`) are gone: the records carry `Duration` fields, and timestamps are `Timestamp` records (see below). A negative `Duration` throws `ArgumentError` where it crosses into the native library.
>
> The generated async methods return `UniffiRustFuture<T>`, a `Future<T>` with `cancel()`; `await` and `Future<T>` assignments are unchanged, but a custom implementation of a generated interface must return it.
>
> The Android build requires API 26 (Android 8.0): raise `minSdk` to 26.
>
> ### `Moq.connect` takes nested options
>
> `ConnectOptions` mirrors the FFI's client config:
>
> | 0.1 | 0.2 |
> | --- | --- |
> | `tlsVerify: false` | `tls: ClientTls(insecure: true)` |
> | `tlsRoots`, `tlsSystemRoots`, `tlsFingerprints`, `tlsCert`, `tlsKey` | `tls: ClientTls(roots:, systemRoots:, fingerprints:, cert:, key:)` |
> | `maxStreams` | `quic: QuicConfig(maxStreams: n)` |
> | `websocketEnabled`, `websocketDelay` | `websocket: WebSocketConfig(enabled:, delay:)` |
> | `reconnect: false` | `once: true` |
> | `subscribe` | `consume` |
>
> A value the native side cannot use throws `ConfigMoqException`, a bad bind address included. `Backoff`'s `initialUs`, `maxUs`, and `timeoutUs` are `Duration?` `initial`, `max`, and `timeout`, and `multiplier` is optional: null keeps the default and zero means zero, so where `timeoutUs: 0` retried forever, pass `timeout: null`, and a zero `timeout` gives up at the first failure. `maxUnlimited: true` lifts the cap on the delay.
>
> `SSLKEYLOGFILE` alone no longer writes TLS session secrets: set `QuicConfig(keylog: true)` or `ListenOptions(keylog: true)` too. A zero `timeout`, `QuicConfig.idleTimeout`, or `pingInterval` is refused: pass `timeoutUnlimited: true`, `idleTimeoutUnlimited: true`, or a null `pingInterval`.
>
> ### Connecting, state, and closing
>
> - `Moq.connect` resolves once the first session is established and never retries the first dial: it throws that dial's error, or the relay's refusal of the credential (`e.isAuth`), so connect again. A session counts as established once the peer accepts its credential (on moq-lite 03/04, once it stays up 1s).
> - `session.status()` and `ConnectionStatus` are `session.state()` and `stateChanged(after: state.revision)`, returning `ConnectionState` (`revision`, `connects`, `phase`). Switch on `phase`: `ConnectionPhaseConnecting`, `ConnectionPhaseConnected`, `ConnectionPhaseDisconnected`, `ConnectionPhaseMigrating`, `ConnectionPhaseClosed`, each carrying its `failure` or `version`.
> - `Moq.epoch` is `moq.session.state().connects`.
> - `Moq.close()` returns `Future<void>`, drains, then releases the session; await it. `Moq.drain()` is gone. `moq.session` throws `StateError` after `close()`. `session.shutdown()` now requests a draining close: await `session.closed()` for it, or `session.cancel(code: 0)` to close at once.
> - `Moq.bandwidth()` is `allocator()`, `Bandwidth` is `Allocator`, `reserve(track:, ...)` takes `demand: track.demand()` and no longer throws, and `Reservation.grant()` is `rate()`.
> - `stats().rttUs` is `rtt` (a `Duration?`), and `estimatedRecvRateBps` is gone: hold `session.recvBandwidth()` (null without PROBE), read `rate()` or await `rateChanged()`, and `cancel()` it.
>
> ### Servers
>
> - `ListenOptions.subscribe` is `consume`. With neither origin, each session gets its own origins instead of sharing one: pass `ListenOptions(publish: origin)`, and the same origin as `consume` to share.
> - `Server.createBroadcast(path)` is gone: call `origin.route(path: ..., options: RouteOptions())` on the origin you passed.
> - `request.accept()` takes its origins: `accept(publish: ..., consume: ...)`, where null inherits the server's. `reject(code:)` takes an application code only: call `rejectUnauthorized()` for 401 or 403.
>
> ### Errors
>
> - Exceptions that carried a positional string (`TransportMoqException`, `InternalMoqException`, `ConnectMoqException`, ...) name it `reason`: read `reason` instead of `v0`.
> - `RejectMoqException` (nothing produced it) and `InvalidRouteMoqException` are gone; `InvalidPatternMoqException` is `InvalidPrefixMoqException`. New: `ConfigMoqException`, `DroppedMoqException`, `ExpiredMoqException`, `InvalidIdentityMoqException`, `OutOfRangeMoqException`, `UnsupportedCatalogMoqException`, and `UnsupportedConfigMoqException`. Audio and video setup throws `UnsupportedConfigMoqException` when no decoder accepts the rendition; try another one there.
> - `ProtocolKind` loses `keyValueFormatting` (compare `code`) and `sessionClosed` (a closed session reads as `ClosedMoqException`), and gains `tooManyRequests`, `expired`, `malformedAuthToken`, `unsupported`, `controlTimeout`, `groupTooLarge`, and `skip`.
> - `Transport` loses `iroh` and gains `webTransport` (`quic` now means raw QUIC only), `tls`, and `unknown`.
> - A panic in a background task throws `TaskMoqException`, and other objects keep running. A call on a request after `accept` or `reject` throws `AlreadyRespondedMoqException`.
> - New: `e.isAuth`, `e.isShutdown`, and `e.retry`.
>
> ### Publishing goes through a route
>
> `Moq.createBroadcast(path)` is `moq.route(path, options: RouteOptions(...))`, and `OriginProducer.createBroadcast(path:)` is `route(path:, options:)`. Each returns a `MoqRoute` (Flutter owns `Route`) whose `broadcast()` is the producer. `BroadcastProducer.announce(route:)` and `unannounce()` are the route's `announce()` and `withdraw()`, and re-pricing is `setCost(cost:)`. A route is announced at once unless `RouteOptions(hidden: true)`: fill it, then `announce()`, to keep 0.1's order. Hold the route while the broadcast should stay announced; cancelling or disposing it retracts it, and closing its broadcast ends both.
>
> `MoqRoute(hops:, cost:, cold:)` is split: what you announce is `RouteOptions(hidden:, cost:, identity:)`, and what announcements report is `RouteInfo` (`cost`, `identity`, `available`).
>
> - `OriginProducer.dynamic_(prefix:, route:)` is `claim(prefix:, options:)`, returning a `Claim` whose `requested()` returns null once the origin closes. `BroadcastRequest.accept(broadcast:)` is `route(options:)`, or `serve(broadcast:)` to answer with a broadcast you already hold.
> - `dynamic_()` on `BroadcastProducer`, `TrackProducer`, and `TrackRequest` is `requests()`; `BroadcastDynamic` and `TrackDynamic` are `BroadcastRequests` and `TrackRequests`. `requestedTrack()` returns null at the end.
> - `TrackRequest.abort(errorCode:)` is `reject(errorCode:)`.
> - `TrackRequests.requestedGroup()` and `GroupRequest` are `requestedFill()` and `Fill`: loop on `fill.wantedChanged()` until it returns null and `accept` each group it names, so each write waits for its fastest reader.
>
> ### Announcements and resolving
>
> - `AnnounceOptions.filter` is gone, and a prefix with a leading, trailing, or doubled `/`, or any `*`, throws: `'live/'` is `'live'`. List the enclosing prefix and filter locally for other shapes.
> - `Moq.announcements()` is `moq.announced().updates()`, a `Stream<AnnounceEvent>` of `AnnounceEventPresent` and `AnnounceEventAbsent`, each with an `announce` (`prefix`, `route`). `AnnounceUpdate` and its `active` and `captures` are gone. A path whose route or publisher changes stays present and is not reported again. `await subscription.cancel()` waits for the pending native read to release.
> - `requestBroadcast(path)` is `request(path)`, `announcedBroadcast(path)` is `follow(path)`, and `AnnouncedBroadcast` is `Following`; on `OriginConsumer` they take `path:`. Pass `identity:` (`Identity.parse(...)`) to refuse every other publisher. After the first call, `following.available()` returns null once the path goes offline; hold `follow` instead of requesting again on a restart.
> - A path with a leading, trailing, or doubled `/` throws instead of collapsing.
> - `BroadcastConsumer.resolve(reference:)` takes the catalog rendition, and waits for a sibling nothing announces yet; add a `.timeout` to bound it.
>
> ### Tracks, subscriptions, and timestamps
>
> - `TrackInfo` is an extension type over `MoqTrackInfo`: `TrackInfo(priority:, maxAge:, refresh:, timescale:, compression:)`. `priority` is signed, higher first, and defaults to 0 where it defaulted to 127: subtract 128 from an old value. `maxAgeUs` is `maxAge`, defaulting to zero, which serves only the live edge: pass `maxAge: null` where a null `maxAgeUs` meant no limit. A null `timescale` now publishes untimed instead of microseconds: pass `timescale: 1000000` to keep 0.1's default. `refresh: TrackRefresh(ratio:, interval:)` and `compression: Compression.deflate()` are new.
> - `Subscription(priority:, maxAgeUs:, groupStart:, groupEnd:)` is `Subscription(delay:, ranges:)`. `maxAgeUs` is `Delay(max: ...)`, a `Duration` where `null` sets no limit; `Delay(min: ...)` is the playout delay where a live join starts. `priority` and an optional `order` move to each `Range`. `groupStart` / `groupEnd` are `Range(start:, end:)` timestamps naming the group containing that time, both inclusive: pass a group's first frame time (`Timestamp.unscaled(key)` on an untimed track) instead of a sequence. `Subscription()` and `defaultSubscription()` are moq-net's defaults. A subscription reads only what its ranges cover.
> - Timestamps are exact `Timestamp(value:, scale:)` records (`Timestamp.unscaled(key)` untimed, `toDuration()`, `Duration.toTimestamp()`). `Frame(payload:, timestampUs:)` is `Frame(payload:, timestamp:)`, required on every write. A timed write is refused when a group rewinds (`TimestampMismatch`) or passes `2^61 - 1` microseconds (`TimeOverflowMoqException`).
> - Groups are keyed by their first frame: `appendGroup()` is `appendGroup(frame:)`, and `createGroup(sequence:)` is `createGroup(frame:)`. `sequence()` on groups is `start()`, `finishAt` takes the final group's start, and `fetchGroup` takes `start:`.
> - `TrackDemand.isUsed()`, `used()`, and `unused()` are `wanted()` and `wantedChanged()`, returning `bool`; await `refresh()` where you refreshed on a join.
> - `FetchGroupOptions.priority` is signed.
> - `recvGroup()` hands out groups already held in the subscription's order, newest first by default: ask `Range(order: Order.ascending)`, or read in order, for oldest first.
> - Reads skip past a group that failed, a publisher's abort included, instead of ending the track. A track whose producer is released unfinished ends its readers with `DroppedMoqException`; a broadcast's close still ends them unroutable. A finished track stays listed until its broadcast closes.
> - `BroadcastProducer.finish()` is gone: call `close()`, or `CatalogProducer.finish()` to end the content first.
>
> ### Datagrams are their own tracks
>
> `TrackProducer.appendDatagram(frame:)` and `TrackConsumer.recvDatagram()` are gone. Create a track with `BroadcastProducer.createDatagrams(name:, info: DatagramInfo(...))` and write each with `write(datagram: Datagram(timestamp:, payload:))`; read with `BroadcastConsumer.datagrams(name:)` and `recv()`. `Datagram.sequence` is gone: a datagram is keyed by its timestamp, so give each one on a track a unique timestamp. Serve on-demand datagram tracks through `BroadcastRequests.datagrams()`.
>
> ### Media lives in `package:moq/media.dart`
>
> The generated `BroadcastProducer.publishAudio`, `publishAudioOnTrack`, `publishVideo`, `publishVideoOnTrack`, `publishVideoStream`, `publishContainer`, `publishContainerStream`, `setCatalogSection`, `removeCatalogSection`, and `setVideoProperties`, and `BroadcastConsumer.catalog`, `subscribeCatalog`, `subscribeMedia`, and `fetchMediaGroup`, are gone, with the `MediaProducer`, `MediaStreamProducer`, `ContainerStreamProducer`, `MediaConsumer`, `MediaGroupConsumer`, and `CatalogConsumer` aliases. Use `media.TrackProducer`, `media.TrackStreamProducer`, `media.ContainerProducer` (empty `data` for a byte stream), `media.CatalogProducer(broadcast:)`, `media.CatalogConsumer.subscribe(broadcast:, delay: Duration.zero)`, `media.TrackConsumer`, and `media.GroupConsumer`. An importer publishes on a `media.Named` or `media.Requested` target, and init records carry no track name. Subscribe and fetch configs take a catalog `media.Rendition` (`media.VideoRendition` or `media.AudioRendition`) and follow its broadcast themselves.
>
> - Format enums are selector objects: `AudioFormat.opus` is `AudioFormat.opus()`, and likewise for `VideoFormat`, `ContainerFormat`, and the pixel format. `VideoFormat.avc3` / `hev1` are `h264()` / `h265()`. Compare with `==`.
> - A media read is a `media.Read`: `ReadFrame`, `ReadGap`, or `ReadEnd`.
> - Producers drop `name`, `used`, `unused`, and `seek`; watch `demand()`, and write the next frame at its timestamp to start a group there.
> - A fMP4 import publishes one Legacy frame per sample; there is no CMAF passthrough format; republish CMAF with `moq import fmp4 --cmaf`.
> - `Video.stalled` is `enabled` with the meaning inverted. `Video` and `Audio` gain `track`, `enabled`, and video `preference`; `Audio` gains `jitter` and `warmup`; `Catalog` gains `timestamp`.
> - `Container` gains `raw`, `cts`, and `unknown` variants; skip an unknown one.
>
> ### JSON lives in `package:moq/json.dart`
>
> `publishJsonSnapshot`, `publishJsonStream`, the binary variants, and their consumers are gone. Wrap a track: `moq_json.SnapshotProducer(broadcast:, track:, config:)` and `StreamProducer(broadcast:, track:)` over `publishTrack`, whose `TrackInfo` needs a `timescale` and carries any `compression`. `SnapshotConfig.deltaRatio` is `deltas` (`false` where it was 0). `update` and `append` take a `timestamp:` from `CatalogProducer.now()`. `SnapshotConsumer(broadcast:, name:)` subscribes itself at a zero delay and skips superseded states (`latest()` for the newest); `StreamConsumer(track:)` reads a subscribed track. Reads return `Value` (`value`, `timestamp`) instead of a string.
>
> ### Additive
>
> No migration: `package:moq/audio.dart` and `package:moq/video.dart` (`Producer`, `Encoder`, `Consumer.subscribe`; video producers and encoders open with `await Producer.open(...)` / `Encoder.open(...)`, await each call, and throw `BusyMoqException` while one is in flight), `GroupProducer.ready(size)`, `TrackProducer.skipGroups`, `largest()`, `TrackConsumer.refresh()`, `BroadcastConsumer.closed()` and `subscribeMeta`, `Moq.tokens()`, `grants()`, `credential(token)`, `viewers()`, `route.setAuth`, `media.Timebase`, JSON windows, `RateControl`, and `versions()`.

### Missing notes

None beyond the replacement above.

### Auto-trait changes

None: api-diff does not cover the Dart wrapper.

### Disposition

- Covered by the replacement section above: #9965, #9979, #9970, #9920, #9848, #9908, #9800, #9719, #9720, #9529, #9359, #9265, #9190, #9151, #9054, #9038, #9002, #8915, #8948, #8954, #8907, #8638, #8478, #8366, #8370, #8293, #8292, #8303, #8088, #8017, #7806, #7678, #7736, #7864, #7847, #7729, #7691, #7697, #7345, #7597, #7489, #7484, #6946, #7311, #7077, #7193, #7046, #7044, #6648, #6752, #6751, #6720, #6660, #6171, #6507, #6436, #6487, #6420, #6168, #6054, #6142, #6250, #6244, #5678, #5677, #5930, #5907, #5919, #5732, #5834, #5560, #5146, #5261, #4519, #4915, #4822, #4917
- No note needed: #9923 (Dart 0.1 had no video encoder), #9876 (Dart 0.1 had no keep-alive knob; `QuicConfig` is new), #9550 (`abortUnwanted` never released), #9251 (grants are new since 0.1), #9196 (net hole wait is `Delay.max`, stated in the Subscription note), #8984 (overturned by PR 9196), #8944 (`CongestionControl` is new since 0.1), #9029 (sockets never released), #8906 and #8897 (`abortUnwanted` added then removed by PR 9550), #8853 (0.1 had no `qlogSupported`), #8850 (`CongestionControl` new since 0.1), #8838 and #8458 (route RTT added and removed on main), #8772 (sockets), #8516 (additive credentials), #8375 (availability events reverted by PR 9151), #8266 (additive `Compression` alias), #8063 (identity continuation on main-only routes), #8204 (anchors never released), #8115 (sockets), #8121 (Dart 0.1 had no video encoder), #7883 (sockets; IETF start fix is behavior only), #7090 (`Viewers` new since 0.1; the exception is in Errors), #7699 (`lower` new since 0.1), #7753 (test-only), #7029 (additive), #7449 (keep-alive config new since 0.1), #6994 (takeover event added then removed), #6923 (media reads stated in the media note; Dart 0.1 had no decoder), #6834 (tokens and grants new since 0.1), #6052 (moq-c package, no Dart surface), #6745 (Dart 0.1 had no decoders), #6177 (tokens new since 0.1), #6744 (main-only exports), #6517 (main-only presets), #6624 (guide alignment only), #6519 (main-only anchors), #6597 (additive JSON window), #6432 (Dart 0.1 had no encoders), #6410 (video `preference` stated in the media note via its default; additive), #6473 (`AnnounceRoute` and route observation, main-only intermediates), #6091 (docs; checksum only), #5926 (`CongestionControl` new since 0.1), #5559 (additive `media.Timebase`), #5356 (additive raw-group decode), #4916 (`live` marker never released), #4384 and #4266 (event renames on main, superseded)

## dart/moq\_ffi (moq\_ffi 0.4.28 -> 0.22)

Published to pub.dev from each `moq-ffi-v*` tag (`release-dart-ffi.yml`), so the last release is `0.4.28`, the moq-ffi crate's version on `release`. Its guide defers generated API to `rs/moq-ffi/MIGRATE.md` through "Follow the core API migration guide".

### Corrections to `## Unreleased`

- "Separate datagram tracks": `append` / `insert` were replaced by `write` in #9965, and `MoqDatagram` lost `sequence`. Replace with:
  > ### Separate datagram tracks
  >
  > Generated bindings expose separate `MoqDatagramProducer`, `MoqDatagramConsumer`, `MoqDatagramInfo`, `MoqDatagramRequest`, and `MoqDatagramRequests` types. Create or subscribe through `MoqBroadcastProducer.createDatagrams(name:, info:)` and `MoqBroadcastConsumer.datagrams(name:)`, write with `MoqDatagramProducer.write(datagram:)`, and read with `recv()`; `MoqTrackProducer.appendDatagram` and `MoqTrackConsumer.recvDatagram` are removed. `MoqDatagram` is `{timestamp, payload}` with no `sequence`, keyed by its timestamp, so give each datagram on a track a unique one. Demand is aggregate subscriber priority, and the broadcast request handler has a separate `datagrams()` queue. Regenerate and rebuild native bindings together with your wrapper.
- "Viewer targets are bounded ([#7090](https://github.com/moq-dev/moq/pull/7090))": `MoqViewers` and `MoqViewer` are new since 0.4.28, so the only migration is the new exception variant. Replace with:
  > ### `OutOfRangeMoqException` ([#7090](https://github.com/moq-dev/moq/pull/7090))
  >
  > `MoqException` gains `OutOfRangeMoqException`, which `MoqViewers.watch`, `setTarget`, and `MoqViewer.update` throw for a viewer ceiling or PROBE target that would sum above 2^53 - 1 bps. Handle the new variant wherever you match the error exhaustively.

### Missing notes

#### Android requires API 26 ([#9908](https://github.com/moq-dev/moq/pull/9908))

The package's Android build requires Android 8.0 (API 26), since video encode and decode use MediaCodec. Raise the app's `minSdk` to 26, or stay on 0.4. The native library no longer bundles `libc++_shared.so`: an app whose own native code links `c++_shared` packages it itself, as the Android Gradle plugin already does for an app with C++ sources.

### Disposition

- Covered by `## Unreleased` (through "Follow the core API migration guide", which defers to `rs/moq-ffi/MIGRATE.md`, plus its own entries): #9848, #9054, #9002, #8906, #8948, #8954, #8907, #8960, #8897, #8853, #8850, #8838, #8638, #8772, #8516, #8458, #8478, #8391, #8375, #8366, #8372, #8370, #8293, #8292, #8266, #8270, #8264, #8063, #8204, #8088, #7670, #8115, #8121, #8017, #7951, #7883, #7806, #7678, #7736, #7864, #7847 (with the correction above), #7729, #7090 (with the correction above), #7752, #7699, #7691, #7697, #7345, #7029, #7489, #7484, #6946, #7311, #7403, #7036, #6994, #7266, #7077, #7193, #6966, #7046, #7044, #6923, #6752, #6751, #6834, #6781, #6745, #6740, #6177, #6744, #6720, #6660, #6465, #6517, #6449, #6171, #6109, #6595, #6519, #6436, #6487, #6597, #6432, #6410, #6473, #6420 ("Native futures support operation cancellation"), #6054, #6142, #6250, #6244, #5678, #5677, #5930, #5926, #5907, #5919, #5732, #5806, #5845, #5834, #5694, #5559, #5560, #5356, #5146, #5261, #4519, #4661, #4915, #4822, #4917, #4916, #4180, #4384, #4266, #4152
- Covered by the Missing notes above: #9908
- No note needed: #8920 (doc comment; checksum only), #8851 (Cargo features only; the published package carries both codecs), #7942 (JS push-to-talk; regenerated bindings only), #7652 (HLS segment numbering; no Dart surface), #7475 (WASM was never a Dart target), #7156 (Rust consumers only), #6445 (moq-net discovery behavior), #7110 (moq-mux behavior; regenerated bindings only), #6530 (moq-transport behavior), #6624 (guide alignment only), #6091 (docs; checksum only), #5771 (OpenH264 is enabled for releases, so the published package is unchanged), #5087 (moq-net behavior), #6052 (moq-c package, no Dart surface), 677d0953 (moq-binary fold; the binary records are covered by the moq-ffi guide's flate entry)

## Decisions

Decided 2026-12-01 (maintainer, /quest-run); the [delta pass](/quest/m3/release/migrate-audit.md) records each.

- Agent: the version files trailing their published versions (`swift/VERSION` 0.5.1, `dart/moq` 0.1.0) are left for the cut, which sets them.

## Notes for the cut

- The binding client defaults leave the idle timeout unset. Use `idleTimeoutDefaults()` (Swift and Dart) or `IdleTimeoutDefaults()` (Go) to display the QUIC and QMux defaults. QMux covers WebSocket, TCP, TLS, and Unix sockets. Set the config field only for a user override. [moq-dev/moq#10367](https://github.com/moq-dev/moq/pull/10367)
- The brief lists #9919, #9920, #9923, #9924, #9930, and #9970 as open, but all are merged on HEAD 18ec1af051, so this audit covers #9920, #9923, and #9970 as landed in every wrapper.
- `swift`, `go/wrapper`, and `dart/moq` each get a full replacement of `## Unreleased`, written from a source diff of `origin/release` against HEAD (plus the moq-ffi records each wrapper aliases or, for Dart 0.1, re-exported wholesale). Their Unreleased sections layer main-only history too deeply for per-entry fixes. The cut should paste the replacements as the version sections (`## 0.5 -> 0.22`, `## 0.7 -> 0.22`, `## 0.1 -> 0.2`).
- `created` (#9967, #10034) surfaces in no binding: `MoqFrame` is `{payload, timestamp}`. No wrapper note.
- \#7403's Impact says Swift `Subscription(...)` must name `maxDelay`; #7697 replaced that field, and on HEAD Swift's `Subscription(...)` names `delay` (Go `Subscription{Delay}`, Dart `Subscription(delay:)`). The replacements use `delay`.
- `abortUnwanted` (#8897, #8906) was added and removed (#9550) before any release: net nothing; Go keeps the additive `Close()` methods.
- `Dropped` vs `Unroutable` (#8881, not tagged for this group, then #9920's `Dropped` error): a released, unfinished producer ends readers with `Dropped` (`MoqError.Dropped`, `ErrDropped`, `DroppedMoqException`); a broadcast close still ends open tracks `Unroutable`. Stated in each replacement.
- Go no longer names an `ffi.*` type in any exported signature: `ProtocolError(err)` became `ProtocolErrorOf` with the wrapper's own struct, `Resolve` moved to `media`, and the `AudioOption`/`VideoOption` funcs over `ffi` inits are gone. Type aliases to generated records (`moq.Frame = ffi.MoqFrame`, ...) remain by design.
- The `go/ffi` hand-written `IsAuthError` -> `IsAuth` (#9920) is a missing note in `go/ffi`'s own guide, since `rs/moq-ffi`'s guide cannot cover a Go-only helper.
- Code blocks in the replacements were not compiled (no toolchains run, per the brief); the cut's compile check should cover them.
- From the Swift pass:
  - \#8881 (`Dropped` vs `Unroutable`) is not in this group's input for `swift` but its net behavior, with #9920's `MoqError.Dropped`, is in the replacement's "Reading tracks" note. #8391 (`.sessionClosed` removed) and #7345 (`.iroh` removed) are likewise not tagged `swift` but are stated in the Errors note, since both change Swift-visible enums.
