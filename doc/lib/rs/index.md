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
| [`moq-tokio`](/lib/rs/moq-tokio) | Connects and listens over QUIC, WebTransport, WebSocket, TCP/TLS, and Unix sockets. |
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
| [`moq-msf`](https://docs.rs/moq-msf) | IETF MSF catalog support. |
| [`moq-hls`](https://docs.rs/moq-hls), [`moq-rtmp`](https://docs.rs/moq-rtmp), [`moq-srt`](https://docs.rs/moq-srt), [`moq-rtsp`](https://docs.rs/moq-rtsp), [`moq-webrtc`](https://docs.rs/moq-webrtc) | Embeddable [protocol gateways](/bin/#gateways). |
| [`moq-relay`](/bin/relay/), [`moq-cli`](/bin/cli) | Embeddable relay server and CLI router. |
| [`kio`](/lib/rs/kio) | Async poll primitives and deterministic clock/simulator. |

Lower-level infrastructure crates (`qmux`, `kuic-sock`, `moq-uring`, `kixel-net`, `moq-ffi`, `libmoq`, `web-transport`) are listed in the [Repository map](/setup/repository).

## Quick start

`moq-tokio` handles transport and reconnects; `moq-net` handles pub/sub:

```bash
cargo add moq-net --features async
cargo add moq-tokio anyhow url
cargo add tokio --features macros,rt-multi-thread
```

Publish a greeting over the network and wait for the connection to end.

```rust
use anyhow::Context;
use moq_net::{Timestamp, frame::Frame, origin::RouteOptions};
use url::Url;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let origin = moq_tokio::origin::spawn();
    let route = origin.route("my-stream", RouteOptions::hidden())?;
    let track = route.broadcast().create_track("message", None).context("track name taken")?;
    let group = track.append_group(Frame::new(Timestamp::unscaled(0), "hello"))?;
    group.finish_at(1)?;
    let _finished = track.finish()?;
    route.announce()?;

    // The route and finished track stay alive while the client serves readers.
    let client = moq_tokio::connect::Config::default().init(Default::default())?;
    let url = Url::parse("https://cdn.moq.dev/anon")?;
    let session = client.with_publisher(&origin).connect(url).await?;
    session.closed().await?;
    Ok(())
}
```

Run the subscriber in a second process. Use the same unique path in both programs.

```rust
use anyhow::Context;
use url::Url;

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    let origin = moq_tokio::origin::spawn();
    let client = moq_tokio::connect::Config::default().init(Default::default())?;
    let url = Url::parse("https://cdn.moq.dev/anon")?;
    let session = client.clone().with_subscriber(origin.clone()).connect(url).await?;
    let mut following = origin.consume().follow("my-stream", None)?;
    let broadcast = following.available().await?.context("publisher offline")?;
    let mut messages = broadcast.track("message")?.subscribe(None).await?;
    while let Some(mut group) = messages.recv_group().await? {
        loop {
            match group.read_frame().await {
                Ok(Some(frame)) => println!("{}", String::from_utf8_lossy(&frame.payload)),
                Ok(None) => break,
                Err(err) => {
                    eprintln!("Skipping the rest of this group: {err}");
                    break;
                }
            }
        }
    }
    session.close().await?;
    client.close().await;
    Ok(())
}
```

- Pass credentials via `Client::with_credentials` (or `Connection::tokens().set(...)` to rotate in band) rather than `?jwt=` in the URL.
- Update discovered addresses in place with `connection.set_addrs(addrs)`, which moves the live session only if its address left the list. `Client::with_target_switch(TargetSwitch::Failback)` also returns it to a restored preferred address.
- Supported URL schemes: `https://` (WebTransport + WebSocket fallback), `moql://`/`moqt://` (raw QUIC), `ws://`/`wss://`, `tcp://`/`tls://`/`unix://`, and `http://` (localhost dev only).
- Call `session.close().await` then `Client::close` for a graceful drain before exiting.
- Runnable examples: [`video.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/video.rs) and [`subscribe.rs`](https://github.com/moq-dev/moq/blob/main/rs/hang/examples/subscribe.rs). See [QUIC tuning](/bin/relay/config#quic).

## Conventions

Every level uses producer/consumer handle pairs (`origin`, `broadcast`, `track`, `group`). Cloning a consumer shares the subscription; dropping the last clone closes it. Core crates expose runtime-agnostic `poll_*` methods plus an opt-in `async` feature; `moq-tokio` wires up Tokio.
