---
title: Swift
description: Async sequences for iOS and macOS via the Moq package
---

# Swift

[![Swift Package Index](https://img.shields.io/github/v/release/moq-dev/moq-swift?label=moq-swift)](https://github.com/moq-dev/moq-swift/releases)

The `Moq` Swift package: de-prefixed types, `AsyncSequence` on every
consumer, `Sendable` handles, and `Task` cancellation that reaches the native
side. It depends on `MoqFFI`, which ships a prebuilt XCFramework with arm64
slices for iOS 16+, the iOS Simulator, and macOS 12.3+.

`Media` owns catalogs, encoded-media importers, and container consumers.
`Media.TrackProducer.audio` / `.video` take a broadcast, an init record, and a
`.named(name:)` or `.requested(request)` target. `Media.CatalogProducer(broadcast:)`
updates catalog properties and sections without keeping the broadcast open.
Its writes fail after closing or releasing the broadcast.
Media timestamps are exact `Timestamp` records, `value` units at `scale` units per second, carried at the track's timescale
(a write at another scale rounds down to it). On macOS 13+ and iOS, `try Timestamp(duration)` converts a `Duration` exactly,
and `try timestamp.duration` rounds down to a whole attosecond.
Publish JSON tracks with `TrackInfo(maxAge: 0, compression: Compression.deflate())`; a `Json` consumer reads one with no option of its own.
Every write takes a timestamp, and the library never substitutes zero or now.
`Json.SnapshotProducer.update`, `Json.StreamProducer.append`, and `Json.WindowProducer.push` and `pop` require a timestamp on the broadcast clock (`Media.CatalogProducer.now()`), the epoch every track in the broadcast shares, so their track needs a timescale.
`Json` consumers yield `Json.Timed` (`value`, `timestamp`); a snapshot consumer yields each state in order,
and `latest()` skips to the newest.
A raw track with a `nil` timescale is untimed: each frame carries `Timestamp.unscaled(key)`, its group's key, whose `scale` is `nil`.
`TrackInfo` names `maxAge`, how long a superseded group stays fresh: `0` serves only the live edge, and `nil` sets no publisher limit, as `nil` does for `Delay.max`.
`TrackInfo.compression` set to `Compression.deflate()` on a raw track sends each group DEFLATE-compressed to `moq-lite-07` peers; other peers, and every reader here, get the original frames.
Whole-frame media writes require caller time; container imports keep their own timeline handling.
Timed raw/data tracks require caller-supplied timestamps. Use `Media.CatalogProducer.now()` to stamp a locally
created event on the broadcast clock; reading it fixes that clock for later media producers.
Share `Media.Timebase(broadcast:)` through `ContainerInit` when several imports use one
source timeline; omitting it keeps an independent offset. A timebase belongs to its
broadcast and does not keep it open. `ContainerProducer` takes chunks split anywhere,
so a raw byte stream needs no other importer.
`.fmp4()` splits each fragment into one frame per sample.
For arrival-order reads, decode each group from `TrackConsumer.recvGroup()` with
`Media.GroupConsumer(group:rendition:)`; frames carry container media time as they land.

```swift ignore
dependencies: [
    .package(url: "https://github.com/moq-dev/moq-swift", from: "<version>"),   // latest: see the badge above
],
targets: [
    .target(name: "MyApp", dependencies: [.product(name: "Moq", package: "moq-swift")]),
]
```

```swift
import Moq

// Subscribe. The sequence is live, so run it in its own Task.
let client = try Client()
let session = try await client.connect(to: "https://relay.example.com")

for try await event in try session.consume.announced(prefix: "live") {
    // A path stays present across publisher restarts: hold follow(path:) to be handed each
    // new run, or nil once it goes offline.
    guard case .present(let announcement) = event else { continue }
    // Prefixes stay origin-relative.
    print(announcement.prefix)
    let broadcast = try await session.consume.request(path: announcement.prefix)
    for try await catalog in try await Media.CatalogConsumer.subscribe(broadcast: broadcast) {
        print(catalog)
    }
}
```

```swift
// Publish encoded frames, or raw pixels with the codec inside the binding (VideoToolbox).
// opusInit, packet, pts, and rgba come from your encoder or capture source.
// Hidden until the catalog is filled; hold the route while it should stay announced.
let route = try session.publish.route(path: "my-stream.hang", hidden: true)
let broadcast = route.broadcast
let audio = try Media.TrackProducer.audio(broadcast: broadcast, initData: Media.AudioInit(format: .opus(), data: opusInit))
try audio.writeFrame(packet, timestamp: Timestamp(value: 20, scale: 1_000))

let video = try await Video.Producer(
    catalog: Media.CatalogProducer(broadcast: broadcast),
    input: Video.EncoderInput(format: .rgba(), width: 1280, height: 720, framerate: Video.FrameRate(numerator: 30000, denominator: 1001)),
    output: Video.EncoderOutput(codec: Video.Codec.h264()),
    track: "camera"
)
try route.announce()
// Wait for a viewer to request the first video group.
try await video.demand().refresh()
try await video.write(Video.Frame(timestamp: pts, data: rgba))
try audio.finish()
try await video.finish()
await viewerDone.value  // Your app signals when the viewer finishes reading.
try broadcast.close()

session.shutdown()
try await session.closed()
```

Raw video encoders take an exact numerator/denominator frame rate, such as 30000/1001. Pass the publication track name to the producer, alongside its input and codec settings. For simulcast, give each rendition the next one down as `lower`: it stops encoding, advertised as disabled, while its bandwidth grant cannot fund it, and resumes once the grant recovers. A rung only disables while the session probes for bandwidth, which on native transports takes kuic with BBR3. A pre-encoded `Media.TrackProducer.video` or `Media.TrackStreamProducer.video` takes `lower` too, as a `Media.Producer` of either kind, which only places it one priority below; follow its reservation with `RateControl`, and while it reports disabled, drop the frames, call `setEnabled(false)` after a `discontinuity()`, and `setEnabled(true)` on the keyframe that resumes it. A `TrackStreamProducer` finds its own frames: `setEnabled(false)` drops what is written to it, and after `setEnabled(true)` it resumes at the stream's next keyframe.

## Things to know

The rest of the [shared feature list](/lib/#what-every-binding-can-do) maps
one to one; the API reference has the names, and [Layers](/lib/layers)
shows which module holds each.

- **Audio groups by time.** Video groups at its keyframes; audio closes a group on the frame that brings it to about 100 ms, so a relay keeps one stream (group) per 100 ms rather than one per packet. Frames forward as they are written either way. `cut()` closes a group early, such as at a segment boundary.
- **Timeline breaks.** On a seek or pause, call `discontinuity()`, then keep timestamps moving forward and resume video on a keyframe.
- **Media reads.** `Media.TrackConsumer`, `Audio.Consumer`, and `Video.Consumer` yield `Read` cases in order: `.frame`, a `.gap` where media was lost, an `.end` where the publisher stopped its encoder, or `.unknown` for a kind this version cannot name, carrying no media, to read past. A gap breaks continuity. An encoder end is not stream EOF: following frames before its endpoint are the old encoder's drain; the first at or past it starts fresh. Decoders default to `.oldest`, which reaches back as far as the maximum delay (zero by default) plus any audio warmup allows. Set `delay: Delay(min: nil, max: nil)` in the decoder output to decode every cached group. Live players use `start: .latest` to join at the playout delay plus any audio warmup, subject to the same limits.
- **Decoded frames hold decoder buffers.** Release each frame from a `Video.Consumer` promptly, or `close()` it to return its buffer while the handle lives, or the decoder stalls. `resize` is best effort, so read each frame's `width()` and `height()`.
- **Closing.** `session.shutdown()` requests a drain immediately; `try await session.closed()` waits up to one second and reports its result. `session.cancel(code:)` closes at once. A drain requested after a cancel reports the cancel's error. Finish or close live tracks first. moq-lite-05 and newer wait for the peer to receive finished tails; older Lite versions and IETF wait only for transport ACKs.
- **Ending cleanly.** When the input ends, finish every track, then call `try finish()` on its `Media.CatalogProducer` to finish the catalog, which ends the content. The broadcast stays announced and keeps serving the finished tracks, so a subscriber still catching up can drain them, until `broadcast.close()`, or releasing its route, takes it offline. How long to keep it up is yours to decide. A track still open at the close ends with `Unroutable` (`Internal` over moq-transport, which has no such code), and one released without a finish ends cleanly while nobody reads it; a reader still reading reads `Dropped` as below unless a request handler served the track: then the next request for the track serves the reader while a request handler is live. That handler must accept it with the info the track was first accepted with: another info ends the track with `MalformedTrack`. Serve an encoder's track with `Video.Producer.requested()` or `Audio.Producer.requested()`, given the request and the settings the track was first served with: `MalformedTrack` catches only a changed track info, not changed codec settings, which its readers decode with. Published upfront, with no handler, or once the producer serving that request is released too before another reader joins, the reader reads `Dropped` in process, or `Internal` across the wire. A media container producer is the exception: finish it, since releasing it unfinished ends its tracks with `Dropped`. A JSON stream or window is renewed like any other track, but a next producer would start its records over, so don't release and recreate one a reader may still want under the same name: keep its producer while idle, or publish a fresh one under a new name or broadcast. Readers follow a publisher's runs by announcement, not by that error: see [identity and recovery](/concept/identity).
- **Stats.** `session.stats()` reports `rtt`, `estimatedSendRateBps`, and the byte and packet counters (`bytesSent`, `bytesReceived`, `bytesLost`, `packetsSent`, `packetsReceived`, `packetsLost`), and `datagramsUnrouted`, the datagrams received for a subscription with no datagram track, reported only on moq-lite 05 and later, which carry datagrams. A field is `nil` when the transport does not report it, which is not the same as zero. `version` names the negotiated protocol. Connect returns once the first session is established, and throws the first dial's error instead, such as a refused credential; it never retries that dial. After that, read the session's coherent `state()` snapshot and wait with that snapshot's revision to observe reconnects. Each watcher keeps its own revision. Hold the owned `BandwidthConsumer` returned by `session.recvBandwidth()` to receive bandwidth estimates. `rate()` reads the current estimate in bits per second and `rateChanged()` waits for a new one. Release the consumer or call `cancel()` when finished; releasing the last consumer stops PROBE; the session and stats snapshots do not request it. Client consumers survive reconnects and report no estimate while disconnected.
- **Viewers.** `session.viewers()` divides the receive estimate among the broadcasts you watch. `watch(maxBps:)` returns a `Viewer` claiming up to a ceiling, the bitrate of the largest rendition you would switch to; its `rate()` reads that viewer's fair share in bits per second, `nil` while there is no estimate (keep the current rendition), and `update(maxBps:)` changes the ceiling. Holding a viewer requests the estimate like `recvBandwidth()`, and releasing or `cancel()`ing it releases the claim. The session sends the summed ceilings as its PROBE target; `setTarget(targetBps:)` overrides that, `0` sends none, and `nil` follows the viewers again. `watch`, `update`, and `setTarget` throw `MoqError.OutOfRange` when the ceilings or the target would pass 2^53 - 1 bps, the most a PROBE target carries.
- **Authorization.** On `moq-lite-07`, the default, `for try await grant in session.grants()` yields the `Grant` the relay sent back and each change, `nil` until it answers and while a client session reconnects. Cancelling the iterating task cancels the native wait.
- **Tokens.** Pass `Client(tokens: [...])` instead of putting the credential in the URL. The first is the connection credential, sent in SETUP and, while an offered version can't carry it there (lite before 07), as the URL's `?jwt=`; each other token widens the grant over AUTH. `try session.tokens()?.set([...])` replaces them before they expire: the next dial presents them, a live AUTH session at once. `try await tokens.answered()` returns once the relay accepts them and throws its refusal with the relay's code. A `?jwt=` already in the URL stays the connection credential, which is how to reach a relay older than this release. Use `for try await status in try tokens.watch(token)` to follow one token's verdict and grant through revocation. `try await watch.next()` returns the current status first, then waits for changes. `watch.status()` peeks without advancing the watch. For a per-request token, `try session.credential(token)` returns a `Credential` that `try route.setAuth(credential)` or `try claim.setAuth(credential)` names (`nil` for none); setting a new one renews the announcement in place. Only the session that minted it carries it, a client session across its reconnects; another session announcing the same route uses its own scope. On moq-transport `answered` resolves at once, since only the request carries the token; on moq-lite the token rides AUTH instead (07 only, unsupported before), so `answered` is the peer's verdict and the grant joins the whole session's, not only the named route's. `try await credential.answered()` throws the peer's refusal, and `credential.cancel()` withdraws it unless a route or claim still names it.
- **Errors.** Diagnostic cases use the `reason:` argument label; match their associated value to inspect it. Protocol errors carry `details`.
- **Catalog timing.** Each catalog a `Media.CatalogConsumer` yields carries the `timestamp` it takes effect at on the broadcast's media timeline. `subscribe(broadcast:)` reads only the newest catalog; a player that holds each update until its media reaches that time passes its playout `delay:` instead, and reads in order every update it may still need.
- **Disabled renditions.** Audio and video convenience decoders reject a catalog configuration with `enabled: false`. Select an enabled rendition from the latest catalog before opening a decoder. Among the video renditions you can decode, prefer the highest `preference`; `0` is the default and `-1` marks a compatibility transcode. Audio and video subscribe setup returns `MoqError.UnsupportedConfig` when the decoder refuses the codec, layout, or description; a player can then try its next ranked rendition. Decoder faults and later peer or decode failures do not report that setup refusal.
- **Subscription defaults.** `Subscription.default` holds moq-net's defaults, whose zero `delay` starts at the newest group and skips a superseded one at once; passing no subscription means the same. Copy it to change a field; building a `Subscription(...)` must name its `Delay(min:max:)`, where a `nil` `max` sets no subscriber limit and a `nil` `min` leaves the target latency unstated. Decoders take the same `Delay`.
- **Track demand.** Obtain a dynamic track request’s `demand()` before accepting it to watch subscribers through the handoff to its producer. The watch does not keep the track alive and ends when the track closes or the request is rejected. Raw tracks and audio retain recent writes for late subscribers. A video encoder with no lower rendition drops unwatched writes and closes until the next viewer. Wait for demand before feeding a finite clip. To end a track nobody wants, release its producer once `wantedChanged()` returns false by dropping every reference to it, which frees it at once; a subscriber that joined since reads `Dropped`, unless the producer served a track request and a request handler is live, which the next request for the track then serves.
- **Group refresh.** `try await demand().refresh()` returns once a subscriber asks for a new group: the first group of a track with none, or a join judged by `TrackInfo(refresh: TrackRefresh(ratio:interval:))`. Write a group starting with a keyframe or snapshot, which answers it, then wait again. The ratio asks on a join once the newest group has grown past that many times its first frame; the interval has a request wait until the newest group is that old, which caps how often you make groups however many subscribers ask. A subscriber asks with `try await consumer.refresh()`, which returns once the request is sent (forwarded upstream, or read by a local publisher); cancelling the task first withdraws it.
- **Relaying.** An origin that relays between sessions, such as one a server takes as both `publish` and `consume`, needs `proxy`: `OriginProducer(proxy: true)`. On moq-lite-07 an origin otherwise sends a peer only the broadcasts published on it, not those it learned from its other sessions; older versions forward both either way.

## Runtime

Native I/O and background tasks run on a Tokio worker pool. Calls awaited by the
host still poll in place; independent native wake callbacks can run concurrently.
The generated bindings resume Swift continuations. Use the appropriate actor
when updating UI state.
A panic in a native background task reaches the pending and later fallible calls
of every object that depends on it as a task error; other objects keep running.

A session closed for exceeding the relay's request caps reports the protocol
kind `ProtocolKind.tooManyRequests`. Reduce
the simultaneous announcements or subscriptions, or ask the relay operator
to adjust the [session limits](/bin/relay/config#session-and-peer), before
reconnecting with the same workload.
A session closed because its credential expired reports `ProtocolKind.expired`, and a request refused for an expired token raises `MoqError.Expired`; refresh the token before retrying. Malformed credentials report `ProtocolKind.malformedAuthToken`; correct the token before reconnecting with it.
A catalog that needs a newer moq-hang draft than this build reads raises `MoqError.UnsupportedCatalog`; upgrade the library to read it.

## Reference

- API source: [swift/Sources/Moq](https://github.com/moq-dev/moq/tree/main/swift/Sources/Moq)
- Source: [`swift/`](https://github.com/moq-dev/moq/tree/main/swift); `just swift check` builds and tests on a Mac
- Packages SPM resolves: [moq-dev/moq-swift](https://github.com/moq-dev/moq-swift), [moq-dev/moq-swift-ffi](https://github.com/moq-dev/moq-swift-ffi)
