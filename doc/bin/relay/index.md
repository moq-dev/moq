---
title: moq-relay
description: The MoQ relay server
---

# moq-relay

`moq-relay` routes broadcasts from publishers to subscribers. It caches recent groups, merges duplicate subscriptions upstream, and never parses media, so one relay carries video, audio, and arbitrary data alike.

## Features

- **QUIC, WebTransport, and WebSocket**: browsers and native clients connect to one process.
- **Path-scoped auth**: JWTs, mTLS, or a custom auth server; see [Authentication](/bin/relay/auth).
- **Clustering**: multi-region routing, link costs, upstream boundaries, and LAN discovery; see [Clustering](/bin/relay/cluster).
- **Group cache**: byte- and memory-headroom-governed RAM cache for late joiners and HLS.
- **HTTP & telemetry**: `/health`, `/ready`, `/metrics`, `/announced`, and `/fetch`; see [HTTP](/bin/relay/http).
- **Zero-downtime upgrades**: Linux socket handoff without dropping active sessions; see [Production](/setup/prod#upgrades).

## Run

```bash
cargo install moq-relay   # or brew, apt, dnf, winget, docker; see Install
moq-relay relay.toml
```

A minimal local development config:

```toml
[listen]
bind = "[::]:4443"
tls.generate = ["localhost"]

[web.http]
listen = "[::]:4443"   # serves the dev certificate fingerprint for browsers

[auth]
public = ""            # anonymous access to everything (development only)
```

Every TOML key is also a `--flag` or `MOQ_*` environment variable (`moq-relay --help` lists all flags). In scratch containers with no `curl`, run `moq-relay --healthcheck http://127.0.0.1:4443/health` against the `[web.http]` (or `[internal]`) listener as a built-in HTTP probe (exits 0 on 2xx). Working configs for dev, prod, and clusters live in [`demo/relay/`](https://github.com/moq-dev/moq/tree/main/demo/relay). See [Configuration](/bin/relay/config) for every section.

## Embed

`moq-relay` is also a Rust library for adding custom HTTP routes, in-process workers, or custom admission logic on the same origin. Its default Cargo features (`metrics`, `toml`, `uring`, `web`) power the standalone binary; library embedders can use `default-features = false` and opt into only the features they need (plus optional `jemalloc`):

```rust
use axum::routing::get;
use moq_relay::{Config, Relay};

let relay = Relay::load(config).await?;
let origin = relay.cluster().origin.clone();
let trigger = relay.shutdown_trigger().clone();
let web = relay.web().routes().route("/hello", get(|| async { "hello" }));
relay.with_web(web).run().await?;
```

- `Relay::load` binds all sockets; clone any handles (`origin`, `shutdown_trigger`, `admissions`, `webrtc`, `srt`, `rtmp`) before calling `run()`.
- `Relay::builder(config)` adds what no flag or TOML key can say before its own `load()`: crypto providers, in-memory certificates and resolvers, mandatory client certificates, custom connection ID generators (`with_listen_cids` and `with_cluster_cids`), a custom congestion controller, a [shared stats registry](/concept/stats#relay-broadcasts), or a separate cluster drain.
- Pass sockets you bound yourself on the same builder, such as ones from systemd socket activation or steered by your own eBPF program. They replace only the bind, so the listener still has to be enabled in the config, except that QUIC needs no `listen.bind` unless a TCP or Unix listener is set:
  - `with_quic_socket`, `with_cluster_socket`, `with_tcp_socket`, `with_unix_socket`, `with_http_socket`, `with_https_socket`, and `with_internal_socket` each take one.
  - `with_quic_worker_sockets` (Linux) takes one per QUIC worker, on tokio or `io_uring`. It requires `with_listen_cids`, whose callback gets the worker's position and no shard, because your steering has to deliver each connection ID to the worker that issued it.
  - `load()` fails for a socket whose listener is not enabled, and for any beside `[handoff] socket`.
- Build custom routes on `relay.web().routes()` so built-in endpoints stay intact.
- To run WebSocket sessions yourself, build a `moq_relay::web::Web` and serve its `session_routes(handler)`, which has only the certificate fingerprint and WebSocket routes.
- Serve WHIP and WHEP on the relay's own QUIC port by passing `relay.webrtc()` to `moq_webrtc::Server::feed`.
- Serve SRT on the same port by passing `relay.srt()` to `moq_srt::Server::feed` (the `demux` feature of `moq-srt`).
- WebRTC and SRT sessions on the QUIC port reconnect across a [handoff](/bin/relay/config#handoff), which carries over only QUIC ones.
- Leave `[auth]` empty to decide admissions in process via `relay.admissions()` ([Authentication](/bin/relay/auth#in-process)).
- See [docs.rs/moq-relay](https://docs.rs/moq-relay) and [`rs/moq-relay/examples/embed.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-relay/examples/embed.rs) for custom transports, peer links, and signal handling.

## Operate

| Task | Guide |
| --- | --- |
| Expose publicly with TLS and Linux tuning | [Production deployment](/setup/prod) |
| Configure JWTs, mTLS, or a custom auth server | [Authentication](/bin/relay/auth) |
| Connect relays across hosts and regions | [Clustering](/bin/relay/cluster) |
| Monitor, inspect, and fetch cached groups | [HTTP endpoints](/bin/relay/http) |

## Troubleshooting

- **Address already in use**: another process holds the UDP or TCP port.
- **Certificate errors**: hostname must match the cert; local browsers need `[web.http]` serving `/certificate.sha256`.
- **Connection timeout**: UDP is blocked or the client URL names the wrong port.
- **Unauthorized / forbidden**: the token's prefixes do not cover the dialed path or broadcast; see [Path matching](/bin/relay/auth#path-matching).
