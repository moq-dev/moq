---
title: moq-relay
description: The MoQ relay server
---

# moq-relay

`moq-relay` routes broadcasts from publishers to subscribers. It caches
groups, merges duplicate subscriptions, and never parses the media, so one
relay serves video, audio, and data alike.

Its transport and HTTP cryptography uses [rind](https://github.com/kixel-ai/rind):
every x86\_64 CPU, aarch64 with NEON (including Raspberry Pi 4, CM4, and
Zero 2 W without crypto extensions), and armv7 are supported.

## Features

- **QUIC, WebTransport, and WebSocket** listeners, so browsers and native clients connect to one process.
- **Path-scoped authentication** with JWTs, mTLS for peers, and anonymous patterns, decided by an auth server or a static grant. See [Authentication](/bin/relay/auth).
- **Clustering** across hosts and regions with hop-list routing, per-link costs, LAN discovery, and dynamic peer lists. See [Clustering](/bin/relay/cluster).
- **A group cache** with byte and age budgets, so late joiners and the HLS gateway can fetch recent history.
- **HTTP endpoints** to list broadcasts, fetch groups, probe health, and scrape Prometheus metrics. See [HTTP](/bin/relay/http).
- **Live stats** published as MoQ tracks per node and per tenant, split by billing tier.
- **Plaintext TCP and Unix-socket listeners** for trusted local workers.
- **Hot reload** of certificates and trust roots.

## Run

```bash
cargo install moq-relay          # or crabx, brew, apt, dnf, winget, docker; see Install
moq-relay relay.toml
```

The `.deb` and `.rpm` systemd service reads `/etc/moq-relay/relay.toml`
using the same positional config argument.

The relay takes one TOML file. A local development config:

```toml
[listen]
bind = "[::]:4443"
tls.generate = ["localhost"]

[web.http]
listen = "[::]:4443"   # serves the certificate fingerprint for local browsers

[auth]
public = ""           # anonymous access to everything; development only
```

Every option is also a `--flag` or `MOQ_*` environment variable, and
`RUST_LOG` controls logging. A `MOQ_*` variable the relay does not read, such as
a misspelling, stops it at startup with the variable named. The
[configuration reference](/bin/relay/config) covers every section, and
[`demo/relay/`](https://github.com/moq-dev/moq/tree/main/demo/relay) has
working configs for development, production, and a cluster. Options renamed
between releases are listed in
[MIGRATE.md](https://github.com/moq-dev/moq/blob/main/rs/moq-relay/MIGRATE.md).

## Embed

`moq-relay` is also a library, for an application that wants extra HTTP
routes or in-process workers against the cluster origin. Load a `Relay`, take
what you need, and call `run`, which keeps the listeners, QUIC workers, and
shutdown inside the relay. An embedded CLI calls
`config.relay.merge(&cli_layer)?` after its own `parse_from_with_settings` to
load the relay file and environment, retain provenance, and refuse obsolete
spellings. Declare `#[usage(unknown_env(prefix = "MOQ_"))]` on the embedding
root to refuse `MOQ_*` variables it does not read. CLI-only fields on the
embedding root stay intact.

```rust
use axum::routing::get;
use moq_relay::{Config, Relay};

let relay = Relay::load(config).await?;
let origin = relay.cluster().origin.clone();
let trigger = relay.shutdown_trigger().clone();
let web = relay.web().routes().route("/hello", get(|| async { "hello" }));
relay.with_web(web).run().await?;
```

- `Relay::load` binds every socket, so a taken port fails there, and the
  accessors report the bound addresses, including ports assigned for `:0`.
- `run` consumes the relay, so clone the handles your tasks need first. Stats
  publishing starts when `run` drives the cluster; an application building a
  `Cluster` itself sets stats in `cluster::Options` and must keep polling the
  returned driver while serving.
- Build on `web().routes()`: `with_web` replaces the router, so `Router::new()`
  drops the built-in routes.
- A route reads the connection's peer address with axum's
  `ConnectInfo<SocketAddr>` extractor. It is the accepted socket, never a
  forwarding header, so behind a proxy it is the proxy.
- `run` drains on SIGTERM or SIGINT from the moment it serves. Before that they
  keep their default action, and still do after a startup error. To own the signals, for
  example to leave DNS before draining, call `with_signals(false)` and fire
  `shutdown_trigger()` yourself. To keep `cluster.listen` and peer dials running
  while public ports refuse new connections, set `Config::cluster_shutdown`
  to a separate observer and fire its trigger when peers should drain.
  Stop extra listeners on your own deadline.
- To serve MoQ from your own `moq_tokio::server::Config`, set its `admission`
  from `relay.shutdown().admission()` and pass `relay.shutdown().clone()` to
  `Connection::with_shutdown`, so the drain waits for its handshakes too.
- To serve a session from any other moq-net transport, such as the in-memory
  one in tests, enable the `test-support` feature, read its SETUP with `moq_net::Server::handshake` and pass
  `Accepted::new(handshake, transport)` to `Connection::accepted`, adding
  `.with_identity(identity)` when that transport verified the peer (see
  [Embedded transports](/bin/relay/auth#embedded-transports)). The client must
  send its path in the SETUP. The server's accept timeout (`moq_net::Server::with_timeout`)
  bounds admission and, on moq-lite 01/02, the SETUP reply too.
- To accept a session on your own transport, as a client or a cluster peer,
  take its lease from `relay.auth().admit(request)`, or `auth::Lease::new`
  with a grant you decided (`link = Peer` for a peer), and pass it to
  `relay.cluster().scope(lease, &request)`. Read the session's SETUP with
  `moq_net::Server::handshake` and pass it to the returned `Admitted::serve`,
  which applies the session's origins, stats, and limits (clearing any origin
  your `Server` set that the session may not use), counts it in the drain,
  abandons a SETUP reply still pending at the drain deadline, and supervises it
  with re-checks, revocation, and the drain's GOAWAY.
- To dial a peer by URL, keep the handle from `relay.cluster().connect(peer)?`.
  Dropping it withdraws your registration. If only handles supply peers, set
  credentials with `Peer::with_token`. The shared `cluster.token` requires a
  static peer or an API list.
- To dial a cluster peer on your own transport, take one
  `relay.cluster().peer_link(Link::Peer)` (or `Link::Upstream`) per link and
  call `link.run(PeerLinkConfig::default(), dial)`. Each dial receives a configured
  `moq_net::Client`. Pin the peer node from the identity your transport
  authenticated, start the session driver, and return the session. The link
  retries with backoff even at startup, handles GOAWAY as a peer restart,
  and stops dialing and drains when `cluster_shutdown` (by default
  `relay.shutdown()`) starts. If you manage sessions yourself, stop redialing
  then and pass the live session to `PeerLink::drain` or drop an idle link.
  Shutdown waits for every `PeerLink` indefinitely. Never count it with `serve()`.
- To decide admissions yourself, leave `[auth]` empty and answer
  `relay.admissions()`; see [Authentication](/bin/relay/auth#in-process).
- To serve WebRTC media (WHIP, WHEP) on the QUIC port, take `relay.webrtc()`:
  ICE, DTLS, and RTP arrive on it, and its `send` answers from the same
  port. On a wildcard bind with several local addresses, set the reply's
  `Transmit.src_ip` to the `Datagram.local` it answers; left `None`, the kernel
  picks the source address, which the peer may not accept. It is `None` once
  taken, and unless the tokio runtime serves QUIC: on a stream-only relay, and
  with `runtime.io_uring`, whose workers do not split the port yet.
- To serve SRT on the QUIC port, take `relay.srt()` and pass it to
  `moq_srt::Server::feed`: callers dial the QUIC port, and each caller's
  address is pinned to SRT once its handshake completes. It is `None` while a
  feed taken earlier is alive, and, like `relay.webrtc()`, unless the tokio
  runtime serves QUIC.
- To serve RTMP on the web ports, take `relay.rtmp()` (`None` once taken) and
  pass each accepted stream to `moq_rtmp::Request::handshake`. The HTTP and HTTPS
  listeners hand it plaintext RTMP, and RTMPS (TLS with no ALPN) already
  decrypted; untaken, the relay closes them.

See [docs.rs/moq-relay](https://docs.rs/moq-relay) and
[`rs/moq-relay/examples/embed.rs`](https://github.com/moq-dev/moq/blob/main/rs/moq-relay/examples/embed.rs).

## Operate

| Task | Guide |
| --- | --- |
| Expose it publicly with TLS and host tuning | [Production deployment](/setup/prod) |
| Decide who may publish and subscribe where | [Authentication](/bin/relay/auth) |
| Add more relays | [Clustering](/bin/relay/cluster) |
| Monitor, debug, fetch history | [HTTP endpoints](/bin/relay/http) |

## Troubleshooting

- **Address already in use**: something else holds the UDP or TCP port.
- **Certificate errors**: the hostname must match the certificate. Local browsers need the fingerprint served over `[web.http]`.
- **Connection timeout**: UDP isn't reaching the relay, or the client URL names the wrong port.
- **Unauthorized / forbidden**: the token's paths don't cover the connection path, or the broadcast a session asked for. See [path matching](/bin/relay/auth#path-matching).
