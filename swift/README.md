# Moq (Swift)

A Swift-native wrapper around the [moq-ffi](https://github.com/moq-dev/moq/tree/main/rs/moq-ffi) UniFFI bindings for [Media over QUIC](https://datatracker.ietf.org/doc/draft-lcurley-moq-lite/): de-prefixed types, `AsyncSequence` streams, throwing initializers, and `Sendable` handles.

## Two packages

The Swift integration ships as two SPM packages, each mirrored to its own repo:

| Package | Mirror | Versioning |
|---|---|---|
| `Moq` (this wrapper) | [moq-dev/moq-swift](https://github.com/moq-dev/moq-swift) | independent (`swift/VERSION`) |
| `MoqFFI` (raw bindings + XCFramework) | [moq-dev/moq-swift-ffi](https://github.com/moq-dev/moq-swift-ffi) | lockstep with the `moq-ffi` crate |

`Moq` depends on `MoqFFI` at `.upToNextMinor`, so a `moq-ffi` patch flows to consumers with no wrapper release. The split mirrors what `py/` does with `moq-rs` (wrapper) and `moq-ffi` (bindings).

## Install

```swift ignore
.package(url: "https://github.com/moq-dev/moq-swift", from: "0.22.2"),
```

SPM resolves `MoqFFI` (and its prebuilt `MoqFFI.xcframework`, attached to the matching `moq-ffi-v*` GitHub Release) transitively. You only depend on `moq-swift`.

## Quick start

```swift
import Moq

let client = try Client()
let session = try await client.connect(to: "https://relay.example.com")

// session.publish and session.consume are always populated: by whatever
// origins you passed as Client(publish:consume:), or by two fresh
// auto-created origins. Pass the same origin to both arguments when the
// duplex session should share one origin.
let announced = try session.consume.announced(prefix: "demos")
for try await event in announced {
    // The listing reports each path once while it stays present, even as its publisher
    // restarts; `session.consume.follow(path:)` hands out each new run, or nil once it
    // goes offline.
    guard case .present(let announcement) = event else { continue }
    // Prefix stays origin-relative: every path at or beneath `demos`.
    print("got broadcast \(announcement.prefix)")

    let broadcast = try await session.consume.request(path: announcement.prefix)
    let catalog = try await Media.CatalogConsumer.subscribe(broadcast: broadcast)
    for try await update in catalog {
        print("catalog: \(update)")
    }
}

session.shutdown()
try await session.closed()
```

To publish through the auto-created origin:

```swift
let route = try session.publish.route(path: "my-stream", hidden: true)
// ... configure tracks on route.broadcast ...
try route.announce() // hidden routes are invisible
```

Cancelling the surrounding Swift `Task` propagates through to the underlying `cancel()` calls on each consumer. `session.shutdown()` requests a drain immediately; `try await session.closed()` waits for it and throws on delivery failure. `cancel(code: 0)` remains immediate.

A note on enum casing: `MoqError` keeps Rust's PascalCase variants, some with no payload (`MoqError.Closed`) and some carrying named fields (`MoqError.Transport(reason: "...")`); plain enums round-trip to lowerCamelCase (`Video.Backend.software`). Selectors Rust can add to are objects with constructors (`Audio.Codec.opus()`, `Audio.SampleFormat.f32()`, `Video.Codec.h264()`, `Compression.deflate()`), and enums Rust can add to (`Transport`, `Video.Surface`, `ConnectionPhase`, `AnnounceEvent`, `Json.WindowEvent`, and each media `Read`) carry an `.unknown` case for what this version cannot name yet, so a `switch` over them needs a case for it.

## API shape

The wrapper fully wraps every stateful handle (`Client`, `Session`, `BroadcastProducer`, `TrackConsumer`, …) and re-exports the plain data records/enums under de-prefixed names via typealias (`Frame`, `Media.Catalog`, `Media.Audio`, `Media.Container`, …). Because the records are typealiased, new fields on the `moq-ffi` side flow through automatically; only new FFI *methods* need a matching wrapper method.

Every consumer conforms to `AsyncSequence`, so `for try await x in consumer` works directly. `TrackConsumer` reads groups in arrival order. Use `subscribeTrackOrdered` or `consumeOrdered` for an `OrderedTrackConsumer` when start order is required.

Incoming server `Request` values expose the query-free `path` before acceptance. It is consistent across transports and is empty for the root or missing path. The encoded `query` may contain credentials.

Create a separate live track with `BroadcastProducer.createDatagrams(name:info:)` and
subscribe with `BroadcastConsumer.datagrams(name:)`. `DatagramProducer.write(_:timestamp:)`
keys each datagram by its timestamp, and `DatagramConsumer.recv()` or its
`AsyncSequence` reads in arrival order. Demand is aggregate subscriber `priority()` /
`priorityChanged(last:)`; `BroadcastRequests.datagrams()` handles on-demand tracks.
Keep payloads below the path MTU. Delivery needs a datagram-capable transport and lite-05
or newer, with no stream fallback. A stream track of the same name is independent.

On lite-05/06, a local datagram handler is asked for an on-demand name without waiting
for the stream handler, and answers it unless a stream track of that name is published. A
relayed broadcast asks its upstream for the datagram track only once the stream track is
not found. lite-07 uses independent requests.

JSON tracks live under the `Json` namespace, mirroring the `moq-json` crate, and carry your own
`Codable` types with the framing handled for you. A producer takes over a
`TrackProducer` and advertises it in the broadcast's catalog, and a consumer subscribes to a track by
name on a `BroadcastConsumer`: `Json.SnapshotConsumer(broadcast:name:priority:delay:)`, or
`Json.StreamConsumer` and `Json.WindowConsumer` with `init(broadcast:name:subscription:)`. You opt into one of three distinct modes: `Json.SnapshotProducer`/`Json.SnapshotConsumer`
(lossy latest-value, a subscriber only sees the newest value), `Json.StreamProducer`/`Json.StreamConsumer`
(lossless append-log, every record preserved in order), or `Json.WindowProducer`/`Json.WindowConsumer`
(a sliding window of records a reader can join at any point, not advertised in the catalog). Values encode/decode at the boundary with
`JSONEncoder`/`JSONDecoder`; the consumer is an `AsyncSequence` of the decoded type. Publish the
track with `TrackInfo(maxAge: 0, timescale: 1_000_000, compression: Compression.deflate())`; consumers read it the same either way. Every JSON write
(snapshot update, stream append, window push or pop) takes a timestamp on the broadcast clock (`Media.CatalogProducer.now()`), so the
track needs a timescale.

## Local development

`sh/swift/check.sh` builds `moq-ffi` for the host, regenerates the UniFFI Swift bindings, builds a single-slice `MoqFFI.xcframework`, and runs `swift test`, which also compiles every Swift sample in this README and `doc/lib/swift`, extracted by `doc/lib/samples.sh`. Requires macOS with `xcodebuild` and `swift` on `$PATH`. Run via `just swift check`; skips cleanly on non-macOS hosts.

Local development uses one **monolithic** `Package.swift` containing both the `Moq` and `MoqFFI` targets plus the path-based XCFramework, so `swift test` and Xcode work against a single package. The split into two packages exists only in the released artifacts, assembled from the two templates below at release time. Because the FFI module is named `MoqFFI` in both layouts, the wrapper sources (`import MoqFFI`) compile identically either way.

## Layout

```text
swift/
  VERSION                     Wrapper's independent version (bump by hand to release)
  Package.swift               Monolithic local-dev manifest (both targets, path-based; used by check.sh + IDEs)
  Package.swift.template      Released WRAPPER manifest (Moq + dep on moq-swift-ffi; REPLACE_FFI_VERSION)
  ffi/Package.swift.template  Released FFI manifest (MoqFFI + binaryTarget; REPLACE_URL/REPLACE_CHECKSUM)
  Sources/
    Moq/                      Ergonomic wrapper (Client, Server, Origin, Broadcast, Track, Media, Audio, …)
    MoqFFI/                   UniFFI-generated swift (populated by check.sh/package-ffi.sh, gitignored)
  Tests/MoqTests/             Smoke tests
```

Edit the templates when changing a released manifest; never copy the monolithic dev-mode form into the release path.

## Publishing to SPM

Two workflows, mirroring the two packages:

- **`release-shared-ffi.yml`** fires on each `moq-ffi-v*` tag (pushed by release-plz) and builds the default-feature libraries once for Go, Kotlin, and Swift. It generates bindings from the built Linux library, then calls **`release-swift-ffi.yml`**, which assembles the `MoqFFI` package via `package-ffi.sh`, attaches `MoqFFI.xcframework.zip` to the `moq-ffi-v*` GitHub Release, verifies the staged package resolves (`verify-ffi.sh`), and mirrors it to [moq-dev/moq-swift-ffi](https://github.com/moq-dev/moq-swift-ffi) on a bare-semver tag (`publish-ffi.sh`).
- **`release-swift-lib.yml`** fires on push to `release` when `swift/VERSION` (or the wrapper sources) change. It reads `swift/VERSION`, checks whether that tag already exists on the mirror (the release gate, the same model release-plz uses for crates), assembles the wrapper via `package.sh` (substituting the `moq-ffi` pin from `rs/moq-ffi/Cargo.toml`), verifies it resolves against the published `MoqFFI` (`verify.sh`), and publishes to [moq-dev/moq-swift](https://github.com/moq-dev/moq-swift) only when the version is new (`publish.sh`).

Both `verify` jobs build a throwaway SPM consumer against the staged package before any mirror push, so a manifest SPM cannot resolve never reaches consumers. The `moq-bot` GitHub App mints a fresh installation token per run, scoped to the relevant mirror.

To release a new wrapper version: bump `swift/VERSION` in a PR. On merge, `release-swift-lib.yml` publishes it.

To dry-run a publish locally against a staged tarball:

```bash
BUILD_VERSION=<v> ./sh/swift/publish.sh --dry-run        # wrapper -> moq-swift
BUILD_VERSION=<v> ./sh/swift/publish-ffi.sh --dry-run    # bindings -> moq-swift-ffi
```

No Apple Developer account or App Store Connect setup needed.
