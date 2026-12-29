---
title: moq-tokio
description: Connect to a relay, rotate credentials, and accept native MoQ sessions on Tokio
---

# moq-tokio

[![crates.io](https://img.shields.io/crates/v/moq-tokio)](https://crates.io/crates/moq-tokio)
[![docs.rs](https://docs.rs/moq-tokio/badge.svg)](https://docs.rs/moq-tokio)

Use `moq-tokio` to dial or serve [MoQ broadcasts](/lib/rs/moq-net) on Tokio.

```bash
cargo add moq-tokio moq-net url
cargo add tokio --features macros,rt-multi-thread
```

## Connect to a relay

Run this inside a Tokio runtime. `connect::Config::init` builds a reusable client.
`with_publisher(&origin)` serves local broadcasts to the relay. `with_subscriber(origin)`
makes remote broadcasts available locally. Omit either direction you do without.

```rust
let origin = moq_tokio::origin::spawn();
let client = moq_tokio::connect::Config::default()
    .init(Default::default())?
    .with_publisher(&origin)
    .with_subscriber(origin.clone())
    .with_credentials(vec![token]);

let url = url::Url::parse("https://relay.example.com/room")?;
let connection = client.connect(url).await?;
let monitor = connection.monitor();
println!("{:?}", monitor.state());

// When the application server supplies a replacement credential:
connection.tokens().set(vec![renewed]);

// After publishing or subscribing through the origin:
connection.close().await?;
client.close().await;
```

Pass server-issued `moq_net::auth::Token` values to `with_credentials`, or omit it for
public access. `connect` waits for initial admission. Keep the returned `Connection`
while using the [origin](/lib/rs/#quick-start) across reconnects (`with_reconnect(false)`
disables redialing; `with_restart(Restart::Handoff)` overlaps replacement connections).
Update discovered addresses in place with `connection.set_addrs(addrs)` (pair with
`Client::with_target_switch(moq_net::reconnect::TargetSwitch::Failback)` to return to a
restored preferred address), or call `client.rebind(...)` after a network interface change
to move QUIC sockets (WebSocket, TCP, and Unix sessions stay on their existing socket; call
`connection.redial()` to request a replacement session).
Use `monitor.failure()` to inspect the last failed attempt. Close each connection before
closing the client so queued data can drain.

A caller-configured URL carrying `?jwt=` cannot be combined with non-empty credentials or
per-dial signers, including an empty `?jwt=`. A `GOAWAY` redirect supplied by the peer may
carry `?jwt=` alongside the configured credentials.

**Cargo features**: `default = ["env-filter", "http-cert", "mdns", "toml", "watch"]` (use
`mdns` for LAN peer discovery, `http-cert` for `http://` dev certificate pinning; opt-in
`json` and `jemalloc`).

## Accept sessions

Given a configured `Server` and an origin containing only public broadcasts, serve
read-only access to each peer. For protected paths, authorize the request and scope
the origin before calling `ok()`. Call `request.reject(...)` to refuse access.

```rust
let mut listener = server.listen().await?;
loop {
    let request = listener.accept().await?.with_publisher(&public);
    tokio::spawn(async move {
        match request.ok().await {
            Ok(session) => println!("Session ended: {}", session.closed().await),
            Err(err) => eprintln!("Handshake failed: {err}"),
        }
    });
}
```

`Request::ok` starts the driver and returns a `moq_net::Session`. Dropping the last
handle closes the connection. Awaiting `closed()` inside the task keeps that peer
connected while the listener accepts the next one.

## Choose a transport

| URL scheme | Transport |
| --- | --- |
| `https://` | WebTransport with WebSocket fallback |
| `http://` | Local development with a certificate fingerprint |
| `moql://`, `moqt://` | Raw QUIC |
| `wss://`, `ws://` | WebSocket over TLS or plaintext |
| `tls://`, `tcp://` | QMux over TLS or plaintext TCP |
| `unix://` | QMux over a Unix socket on Unix hosts |

See [transport selection](/concept/transport) and the [loopback example](https://docs.rs/moq-tokio).
