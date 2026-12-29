---
title: Swift
description: AsyncSequence MoQ client, server, media, and codec bindings for iOS and macOS
---

# Swift

[![Swift Package Index](https://img.shields.io/github/v/release/moq-dev/moq-swift?label=moq-swift)](https://github.com/moq-dev/moq-swift/releases)

`Moq` Swift package: `AsyncSequence` streams, `Sendable` handles, and `Task` cancellation wired to the Rust core via a prebuilt XCFramework (`MoqFFI`) for iOS 16+, iOS Simulator, and macOS 12.3+.

> **Maintenance-only:** the Swift wrapper receives bug fixes and compile-compatibility updates only (new features land in Rust, TypeScript, Python, C++, and C).

```swift ignore
dependencies: [
    .package(url: "https://github.com/moq-dev/moq-swift", from: "<version>"),   // latest: see the badge above
],
targets: [
    .target(name: "MyApp", dependencies: [.product(name: "Moq", package: "moq-swift")]),
]
```

## Subscribe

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

## Publish

```swift
// Publish encoded frames, or raw pixels with the codec inside the binding (VideoToolbox).
// opusInit, packet, pts, and rgba come from your encoder or capture source.
// Hidden until the catalog is filled.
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

## Swift specifics

See [What every binding can do](/lib/#what-every-binding-can-do) and [Layers](/lib/layers) for the shared API (`Moq`, `Media`, `Json`, `Audio`, `Video`).

- **Concurrency & memory**: cancelling a Swift `Task` cancels the underlying native wait; hop to `@MainActor` before updating UI. Call `close()` (or release promptly) on decoded `Video.Consumer` frames so VideoToolbox buffers do not stall.
- **Timestamps**: exact `Timestamp(value:scale:)` records (or `Timestamp.unscaled(key)` on untimed tracks); use `Media.CatalogProducer.now()` for the broadcast clock.
- **Every message**: by default a raw track serves only its newest group, so a chat or event log silently loses most messages. To deliver them all, set both sides: `TrackInfo(maxAge: nil)` on the publisher and `ranges = [Subscription.Range(start: .unscaled(0))]` on a copy of `Subscription.default` on the subscriber, a range starting at time 0 on any track. Iterate the track and read every frame of each group for publish order: the track's `readFrame()` returns only a group's first frame, and `recvGroup()` returns held groups newest first. Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Stats**: `session.stats()` reports `version`, `rtt`, `estimatedSendRateBps`, `bytesSent`, `bytesReceived`, `bytesLost`, `packetsSent`, `packetsReceived`, `packetsLost`, and `datagramsUnrouted` (`nil` when unavailable). Use `session.recvBandwidth()` or `session.viewers()` for receive-rate estimates.
- **Errors**: inspect `err.isAuth`, `err.isShutdown`, `err.retry`, and `err.protocolError`, or match `MoqError` cases (`reason:` and `details`); exceeding relay [session limits](/bin/relay/config#session-and-peer) reports `ProtocolKind.tooManyRequests`.

## Reference

- API source: [`swift/Sources/Moq`](https://github.com/moq-dev/moq/tree/main/swift/Sources/Moq)
- Package repos: [moq-dev/moq-swift](https://github.com/moq-dev/moq-swift), [moq-dev/moq-swift-ffi](https://github.com/moq-dev/moq-swift-ffi)
