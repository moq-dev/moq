---
title: Rust
description: The reference MoQ implementation as modular crates on crates.io
---

# Rust

The Rust crates are the reference implementation of MoQ (MSRV: Rust 1.96+; macOS release builds: 1.98+). Start with [`moq-net`](/lib/rs/moq-net) and `moq-tokio` to connect or serve, then add [`hang`](/lib/rs/hang) / [`moq-mux`](/lib/rs/moq-mux) for media. See [Examples](/setup/examples) and [Applications](/bin/).

## Crates

| Crate | Purpose |
| --- | --- |
| [`moq-net`](/lib/rs/moq-net) | Core pub/sub layer (transport-agnostic): sessions, origins, broadcasts, tracks, groups, frames. |
| [`moq-tokio`](https://docs.rs/moq-tokio) | Connects and listens over QUIC, WebTransport, WebSocket, TCP/TLS, and Unix sockets. |
| [`hang`](/lib/rs/hang) | Media catalog types and frame containers. |
| [`moq-mux`](/lib/rs/moq-mux) | Import/export fMP4, MP4, MPEG-TS, FLV, MKV, Annex-B, and multi-track playback sync. |
| [`moq-video`](/lib/rs/moq-video) | Native camera/screen capture, hardware encode/decode, and `wgpu` rendering. |
| [`moq-audio`](/lib/rs/moq-audio) | Native mic/speaker/system audio, Opus/PCM/AAC codecs, filters, AEC, and mixing. |
| [`moq-watch`](https://docs.rs/moq-watch) | High-level native player (the engine behind `moq play`). |
| [`moq-transcode`](https://docs.rs/moq-transcode) | On-demand ABR rendition ladders (GPU-resident on NVIDIA). |
| [`moq-archive`](https://docs.rs/moq-archive) | [Record and serve broadcasts](/concept/archives) on any `object_store` backend. |
| [`moq-json`](/lib/rs/moq-json) | JSON tracks: snapshots with merge-patch deltas, append streams, sliding windows. |
| [`moq-auth`](/lib/rs/moq-auth) | Relay auth contract, JWT signing/verification, and embeddable auth server. |
| [`moq-stats`](https://docs.rs/moq-stats) | Publish and consume relay traffic telemetry tracks. |
| [`moq-e2ee`](https://docs.rs/moq-e2ee) | Experimental end-to-end encryption ([moq-e2ee](/draft/moq-e2ee)). |
| [`moq-msf`](https://docs.rs/moq-msf) | IETF MSF catalog support. |
| [`moq-hls`](https://docs.rs/moq-hls), [`moq-rtmp`](https://docs.rs/moq-rtmp), [`moq-srt`](https://docs.rs/moq-srt), [`moq-rtsp`](https://docs.rs/moq-rtsp), [`moq-webrtc`](https://docs.rs/moq-webrtc) | Embeddable [protocol gateways](/bin/#gateways). |
| [`moq-relay`](/bin/relay/), [`moq-cli`](/bin/cli) | Embeddable relay server and CLI router. |
| [`kio`](/lib/rs/kio) | Async poll primitives and deterministic clock/simulator. |

Lower-level infrastructure crates (`qmux`, `kuic-sock`, `moq-uring`, `kixel-net`, `moq-ffi`, `libmoq`, `web-transport`) are listed in the [Repository map](/setup/repository).

## Quick start

`moq-tokio` handles transport and reconnects; `moq-net` handles pub/sub:

```rust
// The Origin is the local hub: the session fills it with remote broadcasts
// and serves your local broadcasts out of it.
let origin = moq_tokio::origin::spawn();

let client = moq_tokio::connect::Config::default().init(Default::default())?;
let url = url::Url::parse("https://cdn.moq.dev/anon")?;
// Resolves once the first session is established, or with its error. Reconnects on its own
// after that; `closed()` resolves when it gives up.
let session = client.with_publisher(&origin).with_subscriber(origin.clone()).connect(url).await?;

// Subscribe: wait for a route, resolve the broadcast at its path, read the catalog.
let consumer = origin.consume();
let mut announced = consumer.announced();
while let Some(event) = announced.next().await {
    // Skip retractions. A path stays present across publisher restarts: hold
    // `consumer.follow(path, None)` to be handed each new run.
    let moq_net::announce::Event::Present(update) = event else { continue };
    let broadcast = consumer.request(&update.prefix, Some(update.route.identity().clone())).await?;
    let catalog = broadcast
        .track(hang::Catalog::DEFAULT_NAME)?
        .subscribe(hang::Catalog::default_subscription())
        .await?;
    // moq-mux decodes the catalog; moq-video / moq-audio decode the media.
}
```

```rust
// Publish: create a route on the origin; it owns the broadcast to fill. It stays
// hidden until `announce()`, so no viewer finds it before its tracks exist.
let route = origin.route("my-stream.hang", RouteOptions::hidden())?;
// moq-mux (from a container) or moq-video / moq-audio (from a device) fill
// `route.broadcast()`, creating its tracks and catalog. Then:
route.announce()?;
// Keep the route: dropping it, or closing its broadcast,
// retracts it, and `withdraw()`/`announce()` hide and show the same stream. To
// serve a whole subtree on demand instead, `origin.claim("room", ..)?` returns
// a `Claim` that yields each requested path: answer with `request.route(..)`, `serve` a held
// broadcast, or `reject`.
```

- Pass credentials via `Client::with_credentials` (or `Connection::tokens().set(...)` to rotate in band) rather than `?jwt=` in the URL.
- Supported URL schemes: `https://` (WebTransport + WebSocket fallback), `moql://`/`moqt://` (raw QUIC), `ws://`/`wss://`, `tcp://`/`tls://`/`unix://`, and `http://` (localhost dev only).
- Call `session.close().await` then `Client::close` for a graceful drain before exiting.
- Runnable examples: [`video.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/video.rs) and [`subscribe.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/subscribe.rs). See [QUIC tuning](/bin/relay/config#quic).

## Conventions

Every level uses producer/consumer handle pairs (`origin`, `broadcast`, `track`, `group`). Cloning a consumer shares the subscription; dropping the last clone closes it. Core crates expose runtime-agnostic `poll_*` methods plus an opt-in `async` feature; `moq-tokio` wires up Tokio.
