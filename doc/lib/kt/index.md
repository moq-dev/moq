---
title: Kotlin
description: Coroutines and Flow MoQ bindings for Android and the JVM via dev.moq:moq
---

# Kotlin

[![maven.moq.dev](https://img.shields.io/maven-metadata/v?metadataUrl=https%3A%2F%2Fmaven.moq.dev%2Fdev%2Fmoq%2Fmoq%2Fmaven-metadata.xml\&label=maven.moq.dev)](https://maven.moq.dev/dev/moq/moq/maven-metadata.xml)

`dev.moq:moq` on `maven.moq.dev`: Kotlin Multiplatform wrapper with coroutines, `Flow` streams, and structured cancellation. Pulls in `dev.moq:moq-ffi` with prebuilt native libraries for Android 8.0+ (API 26: arm64-v8a, armeabi-v7a, x86_64) and desktop JVM (Linux, macOS, Windows).

> **Maintenance-only:** the Kotlin wrapper receives bug fixes and compile-compatibility updates only (new features land in Rust, TypeScript, Python, C++, and C).

```kotlin ignore
// settings.gradle.kts
dependencyResolutionManagement {
    repositories {
        maven("https://maven.moq.dev")
        mavenCentral()
    }
}

// build.gradle.kts
dependencies {
    implementation("dev.moq:moq:<version>")   // latest: see the badge above
    implementation("org.jetbrains.kotlinx:kotlinx-coroutines-core:1.9.0")
}
```

## Subscribe

```kotlin
import dev.moq.*
import dev.moq.media.*

// Subscribe. The Flow is live, so run it in its own coroutine.
Moq.connect("https://relay.example.com", ClientConfig(tls = ClientTls(ClientTrustRoots(listOf("ca.pem"), system = false)))) { moq ->
    moq.announced(AnnounceConfig(prefix = "live")).updates().collect { event ->
        // A path stays present across publisher restarts: hold moq.follow(path) to be handed
        // each new run, or null once it goes offline.
        val announce = when (event) {
            is AnnounceEventPresent -> event.announce
            is AnnounceEventAbsent, is AnnounceEventUnknown -> return@collect
        }
        // Prefixes stay origin-relative.
        println(announce.prefix)
        val broadcast = moq.request(announce.prefix)
        println(catalog(broadcast))
    }
}
```

## Publish

```kotlin
// Publish encoded frames, or raw pixels with the codec inside the binding.
// opusInit, packets, pts, and rgba come from your encoder or capture source.
Moq.connect("https://relay.example.com") { moq ->
    // Hidden until the catalog is filled.
    val route = moq.route("my-stream.hang", RouteOptions(hidden = true))
    val broadcast = route.broadcast()
    val audio = dev.moq.media.TrackProducer.audio(broadcast, Named(null), AudioInit(format = AudioFormat.opus(), data = opusInit))
    packets.forEachIndexed { i, packet -> // 20 ms of Opus each
        // Five packets fill a 100 ms group, which closes on its own.
        audio.writeFrame(Frame(payload = packet, timestamp = Timestamp(960uL * i.toULong(), 48_000u)))
    }

    // The codec types live in dev.moq.video (and dev.moq.audio), not the root package.
    val video = dev.moq.video.Producer.open(
        CatalogProducer(broadcast),
        dev.moq.video.ProducerOptions(
            input = dev.moq.video.EncoderInput(format = dev.moq.video.PixelFormat.rgba(), width = 1280u, height = 720u, framerate = dev.moq.video.FrameRate(30000u, 1001u)),
            output = dev.moq.video.EncoderOutput(codec = dev.moq.video.Codec.h264()),
            track = "camera",
        ),
    )
    route.announce()
    // Wait for a viewer to request the first video group.
    video.demand().refresh()
    video.write(dev.moq.video.Frame(timestamp = pts, data = rgba))
    audio.finish()
    video.finish()
    viewerDone.await()  // Your app signals when the viewer finishes reading.
    broadcast.end()
}
```

## Kotlin specifics

See [What every binding can do](/lib/#what-every-binding-can-do) and [Layers](/lib/layers) for the shared API (`dev.moq`, `dev.moq.media`, `dev.moq.json`, `dev.moq.audio`, `dev.moq.video`).

- **Lifecycle**: call `broadcast.end()` to terminate a broadcast immediately (`close()` only drops one handle). `Moq.connect(url) { moq -> ... }` drains finished tracks before returning, unless the block throws or is cancelled. `Moq.connect(url).use { }` / `Moq.close()` cancels immediately without blocking the UI thread; to drain one, call `moq.shutdown()` + `moq.session.closed()` first. Call `close()` (or `use { }`) on decoded video frames promptly.
- **Concurrency**: make one suspending video encoder call at a time per object (`MoqException.Busy` on overlap). Dispatch UI updates to `Dispatchers.Main`.
- **Timestamps**: exact `Timestamp(value, scale)` records (or `Timestamp.unscaled(key)` on untimed tracks); use `CatalogProducer.now()` for the broadcast clock.
- **Every message**: by default a raw track serves only its newest group, so a chat or event log silently loses most messages. To deliver them all, set both sides: `TrackInfo(maxAge = null)` on the publisher and `Subscription.default().copy(ranges = listOf(Range(start = Timestamp.unscaled(0uL))))` on the subscriber, a range starting at time 0 on any track. Read every frame of each group from `nextGroup()` or `groups()` for publish order: the track's `readFrame()` returns only a group's first frame, and `recvGroup()` returns held groups newest first. Caches still drop idle groups (after 30 seconds by default), so this replays recent messages, not a full history.
- **Stats**: `session.stats()` reports `version`, `rtt`, `estimatedSendRateBps`, `bytesSent`, `bytesReceived`, `bytesLost`, `packetsSent`, `packetsReceived`, `packetsLost`, and `datagramsUnrouted` (`null` when unavailable). Use `session.recvBandwidth()` or `moq.viewers()` for receive-rate estimates.
- **Errors**: inspect `error.isAuth`, `error.retry`, `error.reason`, and `error.details`. Exceeding relay [session limits](/bin/relay/config#session-and-peer) reports `ProtocolKind.TOO_MANY_REQUESTS`.

## Reference

- Source: [`kt/`](https://github.com/moq-dev/moq/tree/main/kt) (`javadoc` jars ship alongside releases on `maven.moq.dev`)
- Artifacts: [`dev.moq:moq`](https://maven.moq.dev/dev/moq/moq/maven-metadata.xml), [`dev.moq:moq-ffi`](https://maven.moq.dev/dev/moq/moq-ffi/maven-metadata.xml)
