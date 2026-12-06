# Migrating the Dart moq package

How to update your code for each breaking change, newest first.

## 0.1 -> 0.2

### `package:moq/moq.dart` exports its own names

`package:moq/moq.dart` no longer re-exports `package:moq_ffi`. Use the unprefixed aliases (`OriginProducer`, not `MoqOriginProducer`), import codecs from `package:moq/audio.dart` and `package:moq/video.dart`, catalogs and containers from `package:moq/media.dart`, and JSON tracks from `package:moq/json.dart`, and import raw config records (`MoqClientConfig`, `MoqServerConfig`, ...) from `package:moq_ffi` directly. `MoqRoute`, `MoqServer`, and the exception classes keep their generated names. `moqLogLevel(level:)` is `logLevel(level)`. `Retry` collides with `package:test`'s; hide one in tests that import both.

The duration extensions (`ConnectionStatsDuration`, `BackoffDuration`, `SubscriptionDuration`, `TrackInfoDuration`, `FrameDuration`, `MediaFrameDuration`, `DatagramDuration`) are gone: the records carry `Duration` fields, and timestamps are `Timestamp` records (see below). A negative `Duration` throws `ArgumentError` where it crosses into the native library.

The generated async methods return `UniffiRustFuture<T>`, a `Future<T>` with `cancel()`; `await` and `Future<T>` assignments are unchanged, but a custom implementation of a generated interface must return it.

The Android build requires API 26 (Android 8.0): raise `minSdk` to 26.

Apple builds are arm64 only: `moq_ffi` ships no Intel macOS or x86\_64 iOS simulator library, and its build hook fails a build that includes `x86_64`, the default universal `flutter build macos --release` included. Set `EXCLUDED_ARCHS = x86_64` on the macOS Runner target (`macos/Runner/Configs/Release.xcconfig` and `Debug.xcconfig`), and build iOS simulator targets for the active arch only or set `EXCLUDED_ARCHS[sdk=iphonesimulator*] = x86_64`, using an arm64 simulator.

### `Moq.connect` takes nested options

`ConnectOptions` mirrors the FFI's client config:

| 0.1 | 0.2 |
| --- | --- |
| `tlsVerify: false` | `tls: ClientTls(insecure: true)` |
| `tlsRoots`, `tlsSystemRoots`, `tlsFingerprints`, `tlsCert`, `tlsKey` | `tls: ClientTls(roots:, systemRoots:, fingerprints:, cert:, key:)` |
| `maxStreams` | `quic: QuicConfig(maxStreams: n)` |
| `websocketEnabled`, `websocketDelay` | `websocket: WebSocketConfig(enabled:, delay:)` |
| `reconnect: false` | `once: true` |
| `subscribe` | `consume` |

A value the native side cannot use throws `ConfigMoqException`, a bad bind address included. `Backoff`'s `initialUs`, `maxUs`, and `timeoutUs` are `Duration?` `initial`, `max`, and `timeout`, and `multiplier` is optional: null keeps the default and zero means zero, so where `timeoutUs: 0` retried forever, pass `timeout: null`, and a zero `timeout` gives up at the first failure. `maxUnlimited: true` lifts the cap on the delay.

`SSLKEYLOGFILE` alone no longer writes TLS session secrets: set `QuicConfig(keylog: true)` or `ListenOptions(keylog: true)` too. A zero `timeout`, `QuicConfig.idleTimeout`, or `pingInterval` is refused: pass `timeoutUnlimited: true`, `idleTimeoutUnlimited: true`, or a null `pingInterval`.

### Connecting, state, and closing

- `Moq.connect` resolves once the first session is established and never retries the first dial: it throws that dial's error, or the relay's refusal of the credential (`e.isAuth`), so connect again. A session counts as established once the peer accepts its credential (on moq-lite 03/04, once it stays up 1s).
- `session.status()` and `ConnectionStatus` are `session.state()` and `stateChanged(after: state.revision)`, returning `ConnectionState` (`revision`, `connects`, `phase`). Switch on `phase`: `ConnectionPhaseConnecting`, `ConnectionPhaseConnected`, `ConnectionPhaseDisconnected`, `ConnectionPhaseMigrating`, `ConnectionPhaseClosed`, each carrying its `failure` or `version`, and `ConnectionPhaseUnknown` for a phase this version cannot name yet.
- `Moq.epoch` is `moq.session.state().connects`.
- `Moq.close()` returns `Future<void>`, drains, then releases the session; await it. `Moq.drain()` is gone. `moq.session` throws `StateError` after `close()`. `session.shutdown()` now requests a draining close: await `session.closed()` for it, or `session.cancel(code: 0)` to close at once.
- `Moq.bandwidth()` is `allocator()`, `Bandwidth` is `Allocator`, `reserve(track:, ...)` takes `demand: track.demand()` and no longer throws, and `Reservation.grant()` is `rate()`.
- `stats().rttUs` is `rtt` (a `Duration?`), and `estimatedRecvRateBps` is gone: hold `session.recvBandwidth()` (null without PROBE), read `rate()` or await `rateChanged()`, and `cancel()` it.

### Servers

- `ListenOptions.subscribe` is `consume`. With neither origin, each session gets its own origins instead of sharing one: pass `ListenOptions(publish: origin)`, and the same origin as `consume` to share.
- moq-lite-07 is now the default version, and on it an origin forwards only the broadcasts published on it. An origin that relays between sessions, such as one passed as both `publish` and `consume`, must be created with `OriginProducer(config: OriginConfig(proxy: true))`.
- `Server.createBroadcast(path)` is gone: call `origin.route(path: ..., options: RouteOptions())` on the origin you passed.
- `request.accept()` takes its origins: `accept(publish: ..., consume: ...)`, where null inherits the server's. `reject(code:)` takes an application code only: call `rejectUnauthorized()` for 401 or 403.

### Errors

- Exceptions that carried a positional string (`TransportMoqException`, `InternalMoqException`, `ConnectMoqException`, ...) name it `reason`: read `reason` instead of `v0`.
- `RejectMoqException` (nothing produced it) and `InvalidRouteMoqException` are gone; `InvalidPatternMoqException` is `InvalidPrefixMoqException`. New: `ConfigMoqException`, `DroppedMoqException`, `ExpiredMoqException`, `InvalidIdentityMoqException`, `OutOfRangeMoqException`, `UnsupportedCatalogMoqException`, and `UnsupportedConfigMoqException`. Audio and video setup throws `UnsupportedConfigMoqException` when no decoder accepts the rendition; try another one there.
- `ProtocolKind` loses `keyValueFormatting` (compare `code`) and `sessionClosed` (a closed session reads as `ClosedMoqException`), and gains `tooManyRequests`, `expired`, `malformedAuthToken`, `unsupported`, `controlTimeout`, `groupTooLarge`, and `skip`.
- `Transport` loses `iroh` and gains `webTransport` (`quic` now means raw QUIC only), `tls`, and `unknown`.
- A panic in a background task throws `TaskMoqException`, and other objects keep running. A call on a request after `accept` or `reject` throws `AlreadyRespondedMoqException`.
- New: `e.isAuth`, `e.isShutdown`, and `e.retry`.
- `CancelledMoqException` now means only that you cancelled that handle yourself. A cancelled stream, whether its publisher, the peer, or this side cancelled it (a group `abort()` included), throws a `ProtocolMoqException` whose `details.kind` is `ProtocolKind.cancel`, and a cleanly closed session, `cancel(code: 0)` included, throws `ClosedMoqException`. A NOT\_FOUND or UNAUTHORIZED code from the peer throws `NotFoundMoqException` or `UnauthorizedMoqException` instead of `ProtocolMoqException`. A stream a peer resets with NOT\_SUPPORTED throws `UnsupportedMoqException` instead of a `ProtocolMoqException`.

### Publishing goes through a route

`Moq.createBroadcast(path)` is `moq.route(path, options: RouteOptions(...))`, and `OriginProducer.createBroadcast(path:)` is `route(path:, options:)`. Each returns a `MoqRoute` (Flutter owns `Route`) whose `broadcast()` is the producer. `BroadcastProducer.announce(route:)` and `unannounce()` are the route's `announce()` and `withdraw()`, and re-pricing is `setCost(cost:)`. A route is announced at once unless `RouteOptions(hidden: true)`: fill it, then `announce()`, to keep 0.1's order. Hold the route while the broadcast should stay announced; cancelling or disposing it retracts it, and closing its broadcast ends both.

`MoqRoute(hops:, cost:, cold:)` is split: what you announce is `RouteOptions(hidden:, cost:, identity:)`, where a stable stream's `identity` is a `StableIdentity(id:, epoch:)`, and what announcements report is `RouteInfo` (`cost`, `identity`, `available`).

- `OriginProducer.dynamic_(prefix:, route:)` is `claim(prefix:, options:)`, returning a `Claim` whose `requested()` returns null once the origin closes. `BroadcastRequest.accept(broadcast:)` is `route(options:)`, or `serve(broadcast:)` to answer with a broadcast you already hold under the claim's identity. A routed job mints its own identity unless its options name one, so a remote reader that resolved the path through the claim is reset onto the job once it announces: read such a path with `follow`.
- `dynamic_()` on `BroadcastProducer`, `TrackProducer`, and `TrackRequest` is `requests()`; `BroadcastDynamic` and `TrackDynamic` are `BroadcastRequests` and `TrackRequests`. `requestedTrack()` returns null at the end.
- `TrackRequest.abort(errorCode:)` is `reject(errorCode:)`.
- `TrackRequests.requestedGroup()` and `GroupRequest` are `requestedFill()` and `Fill`: loop on `fill.wantedChanged()` until it returns null and `accept` each group it names, so each write waits for its fastest reader. `fill.priority()` and `order()` throw `CancelledMoqException` after `fill.cancel()`.

### Announcements and resolving

- `AnnounceOptions.filter` is gone, and a prefix with a leading, trailing, or doubled `/`, or any `*`, throws: `'live/'` is `'live'`. List the enclosing prefix and filter locally for other shapes.
- `Moq.announcements()` is `moq.announced().updates()`, a `Stream<AnnounceEvent>` of `AnnounceEventPresent` and `AnnounceEventAbsent`, each with an `announce` (`prefix`, `route`), and `AnnounceEventUnknown` for an event this version cannot name yet, which a `switch` skips. `AnnounceUpdate` and its `active` and `captures` are gone. A path whose route or publisher changes stays present and is not reported again. `await subscription.cancel()` waits for the pending native read to release.
- `requestBroadcast(path)` is `request(path)`, `announcedBroadcast(path)` is `follow(path)`, and `AnnouncedBroadcast` is `Following`; on `OriginConsumer` they take `path:`. Pass `identity:` (`Identity.parse(...)`) to refuse every other publisher. After the first call, `following.available()` returns null once the path goes offline; hold `follow` instead of requesting again on a restart.
- A path with a leading, trailing, or doubled `/` throws instead of collapsing.
- `BroadcastConsumer.resolve(reference:)` takes the catalog rendition, and waits for a sibling nothing announces yet; add a `.timeout` to bound it.

### Tracks, subscriptions, and timestamps

- `TrackInfo` is an extension type over `MoqTrackInfo`: `TrackInfo(priority:, maxAge:, refresh:, timescale:, compression:)`. `priority` is signed, higher first, and defaults to 0 where it defaulted to 127: subtract 128 from an old value. `maxAgeUs` is `maxAge`, defaulting to zero, which serves only the live edge: pass `maxAge: null` where a null `maxAgeUs` meant no limit. A null `timescale` now publishes untimed instead of microseconds: pass `timescale: 1000000` to keep 0.1's default. `refresh: TrackRefresh(ratio:, interval:)` and `compression: Compression.deflate()` are new.
- `Subscription(priority:, maxAgeUs:, groupStart:, groupEnd:)` is `Subscription(delay:, ranges:)`. `maxAgeUs` is `Delay(max: ...)`, a `Duration` where `null` sets no limit; `Delay(min: ...)` is the playout delay where a live join starts. `priority` and an optional `order` move to each `Range`. `groupStart` / `groupEnd` are `Range(start:, end:)` timestamps naming the group containing that time, each a group's start as `Timestamp.unscaled(start)` in the track's timescale instead of a sequence; a scaled one throws `TimestampMismatch`. `end` is inclusive where `groupEnd` was exclusive: pass the last wanted group's start, and `ranges: []` where `groupEnd` was 0. A range with a start is a history floor whose groups never go stale, unlike a live join's `max`: to keep a live subscription's age budget above a floor, leave the range's start unset, so `delay` places it, keep any `end`, and skip groups below the floor in your read loop. `Subscription()` and `defaultSubscription()` are moq-net's defaults. A subscription reads only what its ranges cover.
- Timestamps are exact `Timestamp(value:, scale:)` records (`Timestamp.unscaled(key)` untimed, `toDuration()`, `Duration.toTimestamp()`). `Frame(payload:, timestampUs:)` is `Frame(payload:, timestamp:)`, required on every write. A timed write is refused when a group rewinds (`TimestampMismatch`) or passes `2^61 - 1` microseconds (`TimeOverflowMoqException`).
- Groups are keyed by their first frame: `appendGroup()` is `appendGroup(frame:)`. `sequence()` on groups is `start()`, `finishAt` takes the exclusive start past the final group instead of a sequence, and `fetchGroup` takes `start:`.
- `TrackProducer.createGroup(sequence:)` is `createGroup(frame:)` on the track's `requests()` handle, a `TrackRequests`; use `appendGroup` for groups that arrive in order. Groups below a created one that the track never produced stay owed while a `TrackRequests` handle lives, and are skipped once the last one is released. Declare groups you will not produce with `TrackRequests.skipGroups(start:, end:)` (final) or `dropGroups(start:, end:)` (dropped as not found).
- `GroupProducer.abort(errorCode:)` is `abort()`, with no code: its readers end with a cancel, and a reader still owed the group asks the track's requests for it again. Call `skip()` instead for a group that will never exist.
- `TrackDemand.isUsed()`, `used()`, and `unused()` are `wanted()` and `wantedChanged()`, returning `bool`; await `refresh()` where you refreshed on a join.
- `FetchGroupOptions.priority` is signed.
- `recvGroup()` hands out groups already held in the subscription's order, newest first by default: ask `Range(order: Order.ascending)`, or read in order, for oldest first.
- Reads skip past a group that failed, a publisher's abort included, instead of ending the track. `TrackProducer.abort(errorCode:)` is gone: call `close()` to stop a track unfinished, and refuse a requested track with a code through `TrackRequest.reject(errorCode:)` before accepting it. A track whose producer is closed or released unfinished ends its readers with `DroppedMoqException`; a broadcast's close still ends them unroutable. A finished track stays listed until its broadcast closes.
- `BroadcastProducer.finish()` is gone: call `close()`, or `CatalogProducer.finish()` to end the content first.

### Datagrams are their own tracks

`TrackProducer.appendDatagram(frame:)` and `TrackConsumer.recvDatagram()` are gone. Create a track with `BroadcastProducer.createDatagrams(name:, info: DatagramInfo(...))` and write each with `write(datagram: Datagram(timestamp:, payload:))`; read with `BroadcastConsumer.datagrams(name:)` and `recv()`. `Datagram.sequence` is gone: a datagram is keyed by its timestamp, so give each one on a track a unique timestamp. Serve on-demand datagram tracks through `BroadcastRequests.datagrams()`.

### Media lives in `package:moq/media.dart`

The generated `BroadcastProducer.publishAudio`, `publishAudioOnTrack`, `publishVideo`, `publishVideoOnTrack`, `publishVideoStream`, `publishContainer`, `publishContainerStream`, `setCatalogSection`, `removeCatalogSection`, and `setVideoProperties`, and `BroadcastConsumer.catalog`, `subscribeCatalog`, `subscribeMedia`, and `fetchMediaGroup`, are gone, with the `MediaProducer`, `MediaStreamProducer`, `ContainerStreamProducer`, `MediaConsumer`, `MediaGroupConsumer`, and `CatalogConsumer` aliases. Use `media.TrackProducer`, `media.TrackStreamProducer`, `media.ContainerProducer` (empty `data` for a byte stream), `media.CatalogProducer(broadcast:)`, `media.CatalogConsumer.subscribe(broadcast:, delay: Duration.zero)`, `media.TrackConsumer`, and `media.GroupConsumer`. An importer publishes on a `media.Named` or `media.Requested` target, and init records carry no track name. Subscribe and fetch configs take a catalog `media.Rendition` (`media.VideoRendition` or `media.AudioRendition`) and follow its broadcast themselves.

- Format enums are selector objects: `AudioFormat.opus` is `AudioFormat.opus()`, and likewise for `VideoFormat`, `ContainerFormat`, and the pixel format. `VideoFormat.avc3` / `hev1` are `h264()` / `h265()`. Compare with `==`.
- A media read is a `media.Read`: `ReadFrame`, `ReadGap`, `ReadEnd`, or `ReadUnknown`, a kind this version cannot name yet: read past it.
- Producers drop `name`, `used`, `unused`, and `seek`; watch `demand()`, and write the next frame at its timestamp to start a group there.
- A fMP4 import publishes one Legacy frame per sample; there is no CMAF passthrough format; republish CMAF with `moq import fmp4 --cmaf`.
- `Video.stalled` is `enabled` with the meaning inverted. `Video` and `Audio` gain `track`, `enabled`, and video `preference`; `Audio` gains `jitter` and `warmup`; `Catalog` gains `timestamp`.
- `Container` gains `raw`, `cts`, and `unknown` variants; skip an unknown one.

### JSON lives in `package:moq/json.dart`

`publishJsonSnapshot`, `publishJsonStream`, the binary variants, and their consumers are gone. Wrap a track: `moq_json.SnapshotProducer(broadcast:, track:, config:)` and `StreamProducer(broadcast:, track:)` over `publishTrack`, whose `TrackInfo` needs a `timescale` and carries any `compression`. `SnapshotConfig.deltaRatio` is `deltas` (`false` where it was 0). `update` and `append` take a `timestamp:` from `CatalogProducer.now()`. `SnapshotConsumer(broadcast:, name:)` subscribes itself at a zero delay and skips superseded states (`latest()` for the newest); `StreamConsumer(track:)` reads a subscribed track. Reads return `Value` (`value`, `timestamp`) instead of a string.

### Additive

No migration: `package:moq/audio.dart` and `package:moq/video.dart` (`Producer`, `Encoder`, and `Consumer.subscribe(broadcast:, config: TrackConfig(...))`; audio and video encoders open with `await Encoder.open(...)` and video producers with `await Producer.open(...)`, each call is awaited, and a video call throws `BusyMoqException` while another is in flight; select a video backend with `Hardware()`, `Software()`, or `Named(name)`, and build a sample format with `SampleFormat.f32()`), `GroupProducer.ready(size)` and `skip()`, `TrackProducer.largest()`, `TrackConsumer.refresh()`, `BroadcastConsumer.closed()` and `subscribeMeta`, `Moq.tokens()`, `grants()`, `credential(token)`, `viewers()`, `route.setAuth`, `media.Timebase`, JSON windows, `RateControl`, `versions()`, `idleTimeoutDefaults()` (the QUIC and QMux idle timeouts to display while `QuicConfig.idleTimeout` is null), `ConnectOptions(implementation:)` and `ListenOptions(implementation:)` (your own product tokens, advertised ahead of the package's), `OriginConfig(proxy:)`, and `cancel()` on `Reservation`, `Viewer`, `TrackDemand`, and `Fill` to release each before it is disposed.
