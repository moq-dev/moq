---
title: Rust
description: The reference implementation, as a set of crates on crates.io
---

# Rust

The Rust crates are the reference implementation of MoQ. Find published crates on
[crates.io](https://crates.io/search?q=moq) and their API docs on docs.rs.

Building the crates requires Rust 1.96 or later. For release builds on macOS,
use Rust 1.98 or later so macOS 27 can load stripped libraries reliably.

Start with [moq-net](/lib/rs/moq-net) and `moq-tokio` for a connection,
then add [hang](/lib/rs/hang) for media. To run a tool without embedding it,
see [Applications](/bin/). [Examples](/setup/examples) links runnable consumers;
[Repository map](/setup/repository) locates internal crates and their tests.

Transport cryptography defaults to [rind](https://github.com/kixel-ai/rind).
It supports every x86\_64 CPU, aarch64 with NEON (including Raspberry Pi 4,
CM4, and Zero 2 W without crypto extensions), and armv7. Setup reports a
missing required CPU feature before starting transport cryptography.

### Another crypto provider

<!-- TODO(maintainer): write this section. Notes on what to cover:
- Install any rustls `CryptoProvider` (ring, aws-lc-rs in FIPS mode, OpenSSL, SymCrypt) with
  `CryptoProvider::install_default` before building a moq-tokio, moq-uring, kuic, or qmux config.
- MoQ installs rind as the default the first time it reads one, so a later install fails.
- QUIC needs TLS13_AES_128_GCM_SHA256 with QUIC support, and QUIC servers also need
  TLS13_AES_256_GCM_SHA384. Without them a client still dials tls:// and wss://.
- Fingerprints and mDNS secrets need a TLS 1.3 SHA-256 suite.
- What still runs on rind: the QUIC Retry tag (RFC 9001's public key), constant-time compares,
  self-signed certificate generation, the DIT guard.
- moq-net, hang, and moq-mux use no crypto at all; moq-auth and the binaries stay on rind.
- A dial must use its endpoint's provider handle (`Endpoint::provider()`).
-->

## Crates

| Crate | Does |
| --- | --- |
| [moq-net](/lib/rs/moq-net) | The pub/sub layer: sessions, origins, broadcasts, tracks, groups, frames. Transport-agnostic. |
| [moq-tokio](https://docs.rs/moq-tokio) | Connects and listens over QUIC, WebTransport, WebSocket, TCP with or without TLS, or Unix sockets (Unix only), from config or CLI flags. |
| [qmux](https://docs.rs/qmux) | QUIC streams, datagrams, and flow control over TCP, TLS, WebSocket, and Unix sockets (Unix only), on kuic's state machine. |
| [kuic-sock](https://docs.rs/kuic-sock) | Socket binding and CPU pinning for thread-per-core listeners. |
| [moq-uring](https://docs.rs/moq-uring) | Experimental Linux io\_uring server for moq-lite. |
| [hang](/lib/rs/hang) | The media layer: catalog, containers, ordered frame delivery. |
| [moq-mux](/lib/rs/moq-mux) | Import and export fMP4/CMAF, MPEG-TS, Matroska, FLV, and Annex-B, and import and index regular MP4. |
| [moq-archive](https://docs.rs/moq-archive) | [Record and serve broadcasts](/concept/archives) on any `object_store` backend. |
| [moq-video](/lib/rs/moq-video) | Native capture, hardware encode/decode (Apple, Windows, NVIDIA, VAAPI, V4L2, Android), and GPU rendering. |
| [kodecs-v4l](https://docs.rs/kodecs-v4l) | Safe Video4Linux 2 bindings, from [moq-dev/kodecs](https://github.com/moq-dev/kodecs). |
| [kodecs-vaapi](https://docs.rs/kodecs-vaapi) | VA-API H.264 and H.265 hardware encode and decode, loading libva at runtime, from [moq-dev/kodecs](https://github.com/moq-dev/kodecs). |
| [moq-audio](/lib/rs/moq-audio) | Microphone and speaker, Opus/PCM/AAC codecs, echo cancellation. |
| [moq-watch](https://docs.rs/moq-watch) | A native `@moq/watch`: follows a broadcast, picks renditions within the receive estimate, and hands out synced pictures and PCM (or plays a speaker) through handles. `moq play` is a shell around it. |
| [moq-transcode](https://docs.rs/moq-transcode) | Just-in-time rendition ladders, GPU-resident on NVIDIA. |
| [moq-auth](/lib/rs/moq-auth) | Relay authorization: JWT signing and verification, and the auth server contract. |
| [moq-json](/lib/rs/moq-json) | JSON over tracks: snapshots with merge-patch deltas, or append logs. |
| [moq-e2ee](https://docs.rs/moq-e2ee) | Experimental end-to-end encryption of groups, datagrams, and track names, bound to each broadcast and publisher instance, so relays forward content they cannot read; implements the [e2ee draft](/draft/moq-e2ee). |
| [moq-msf](https://docs.rs/moq-msf) | The IETF MSF catalog. The LOC container is `moq_mux::container::loc`. |
| [moq-stats](https://docs.rs/moq-stats) | Publish and consume relay traffic counters as tracks. |
| [kio](/lib/rs/kio) | The async primitives everything polls through, and one clock for time and timers on tokio and a deterministic test simulator. |
| [kixel-net](https://docs.rs/kixel-net) | Media-agnostic networking primitives (paths, identities, grants, GOAWAY), the poll transport traits, and the sans-IO path-vector router that `moq-net` builds on. |
| [moq-hls](https://docs.rs/moq-hls), [moq-rtmp](https://docs.rs/moq-rtmp), [moq-srt](https://docs.rs/moq-srt), [moq-rtsp](https://docs.rs/moq-rtsp), [moq-webrtc](https://docs.rs/moq-webrtc) | The [gateways](/bin/), as libraries you can embed with your own auth. |
| [moq-ffi](https://docs.rs/moq-ffi), [libmoq](/lib/c/) | The UniFFI core behind the language bindings, and the C ABI. |
| [moq-relay](/bin/relay/), [moq-cli](/bin/cli) | The relay and the `moq` command. You can also [embed the relay](/bin/relay/#embed). |
| [web-transport](https://github.com/moq-dev/web-transport) | The WebTransport traits and the browser transport, in a sibling repository. |

## Quick start

`moq-tokio` configures the endpoint; `moq-net` does the protocol.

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
// Publish: create a route on the origin; it owns the broadcast to fill.
let route = origin.route("my-stream.hang", RouteOptions::default())?;
// moq-mux (from a container) or moq-video / moq-audio (from a device) fill
// `route.broadcast()`. Keep the route: dropping it, or closing its broadcast,
// retracts it, and `withdraw()`/`announce()` hide and show the same stream. To
// serve a whole subtree on demand instead, `origin.claim("room", ..)?` returns
// a `Claim` that yields each requested path: answer with `request.route(..)`, `serve` a held
// broadcast, or `reject`.
```

The connection and origin helpers spawn their drivers. Watch
`session.closed()` alongside the announcement loop to handle a connection
that gives up. Before exiting, `session.close().await` delivers what was
already queued, then `Client::close` sends the QUIC close. Runnable examples:
[`rs/hang/examples/video.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/video.rs)
(publish) and
[`subscribe.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/subscribe.rs).

URLs may be `https://` (QUIC or WebTransport, with a WebSocket fallback),
`moql://`/`moqt://` (raw QUIC), `ws://`/`wss://` (WebSocket), or
`tcp://`/`tls://`/`unix://` (qmux). Put credentials in
`Client::with_credentials` (or `connect::Target::tokens`) rather than the URL: the first rides SETUP (and
`?jwt=` while an offered version needs it), each other widens the grant in band,
and `Connection::tokens().set(...)` replaces them before they expire, with
`answered().await` reporting the relay's verdict and `watch(&token)` following one
token's own verdict and grant, revocations included (and, for the connection credential,
a dial the relay refuses for auth before any session, such as with HTTP 401). A `?jwt=`
already in the URL stays the connection credential, which reaches an older
relay. `http://` is for a relay on localhost only: it fetches the certificate
fingerprint unauthenticated, so never send a token over it. QUIC tuning shares
the relay's settings; see the [relay reference](/bin/relay/config#quic).

## Conventions

The API is producer/consumer pairs at every level (origin, broadcast, track,
group). Producers write and consumers read; cloning a consumer shares the
subscription, and the last clone dropping closes it. The core exposes
executor-agnostic `poll_*` methods with optional async helpers; `moq-tokio`
handles native runtime integration. Errors are typed enums with `thiserror`.
