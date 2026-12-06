# Migrating moq-uring

How to update your code for each breaking change, newest first.

## 0.0 -> 0.22

### QUIC runs on kuic ([#5664](https://github.com/moq-dev/moq/pull/5664), [#8853](https://github.com/moq-dev/moq/pull/8853))

The QUIC stack is kuic instead of noq. Rename the `noq` cargo feature to `quic`, and drop
the `qlog` feature: qlog support always compiles. A qlog directory gets one file per
endpoint and one per dial instead of one per connection.

### Connections and WebTransport sessions implement moq-net's poll traits ([#7707](https://github.com/moq-dev/moq/pull/7707), [#7771](https://github.com/moq-dev/moq/pull/7771), [#6176](https://github.com/moq-dev/moq/pull/6176))

`quic::Connection` and `quic::web::Session` no longer implement `web_transport_trait`;
the dependency is gone. Their opens, accepts, datagram receive, and close waits are
inherent `poll_*` methods taking `&self` and a caller-owned `&kio::Waiter`, and opens take
a `send::Options { group, priority }` with full `i64` priorities. Hand a session to
moq-net as `transport::Local::new(session)`, and call moq-net's `connect`, `accept`, or
`handshake` in place of the removed `connect_lite`, `accept_lite`, and
`accept_request_lite`. `web::Session::raw(connection)` wraps a raw QUIC connection.
Custom transports implement `moq_net::transport::poll` directly.

Use `quic::web::send::Stream` and `quic::web::recv::Stream` (and `quic::send::Stream` /
`quic::recv::Stream` on a raw connection) instead of `SendStream` and `RecvStream`. Their
errors are `send::Error` and `recv::Error`. `finish(self)` returns a `send::Finished`,
which can be awaited for acknowledgement or a peer stop; `reset(self, code)` and
`stop(self, code)` consume their stream. Each stream exposes its ID as `id()`.

`web::Request::request()` returns a `web::ConnectRequest`: read `url` and
`protocols` there instead of `Request::url()` and `protocols()`. `Request::connection()`
names the underlying QUIC connection. `Request::respond` takes
`impl Into<web::ConnectResponse>` and requires status OK, replacing
`web::Response`; `reject` takes `impl Into<web::ConnectResponse>` with a 4xx or 5xx
status, so an `http::StatusCode` or a response carrying headers such as `Retry-After`,
replacing `web::Rejected`.

A receive stream's `closed()` observes an empty FIN without a read; when there is
payload, read it before waiting for close. Invalid stream error codes fail as
`InvalidReset` or `InvalidStopped` rather than looking like a clean end.

### QUIC method names and signatures match the core and Tokio driver

Construct an endpoint with `quic::Endpoint::new(config, socket)` instead of
`new(socket, config)`. `quic::Connection::remote_addr()` is `remote_address()`, and
reports the live peer address, following migration instead of caching the handshake
address. `Connection::close(code, reason)` takes a `VarInt` code and a UTF-8 `&str`.

`quic::Connection::peer_chain()` is now `peer_identity()` and returns
`Option<Vec<CertificateDer<'static>>>`, mirroring moq-tokio.
Use `cert.to_vec()` for raw DER.

### `quic::Transport` is `quic::transport::Config`, and congestion is a `kongest` factory ([#7045](https://github.com/moq-dev/moq/pull/7045), [#8944](https://github.com/moq-dev/moq/pull/8944), [#9876](https://github.com/moq-dev/moq/pull/9876), [#9931](https://github.com/moq-dev/moq/pull/9931), [#10130](https://github.com/moq-dev/moq/pull/10130))

- `quic::Transport` is `quic::transport::Config`, which is `#[non_exhaustive]`: start from
  `Default::default()` and set its fields.
- `idle_timeout` is an `Option<Duration>`; use `None` for no idle timeout, where zero was.
- `keep_alive` is `limits.ping_interval`. `None` (the default) now derives it from the
  effective idle timeout instead of sending none; zero is refused.
- `max_streams` is `limits.max_streams` (see "QUIC limits are `kuic::Limits`").
- `quic::Congestion` is removed: `congestion` is an `Arc<dyn kongest::Factory + Send + Sync>`.
  `Congestion::Delay` is `Arc::new(kongest::bbr3::Config::default())`, now the default, and
  `Congestion::Loss` (0.0.26's default) is `Arc::new(kongest::cubic::Config::default())`.
- New: `handshake_timeout` and `mtu_discovery`.

### QUIC limits are `kuic::Limits` ([#5871](https://github.com/moq-dev/moq/pull/5871))

`quic::Limits` is `kuic::Limits`, where each `None` field keeps that limit's default, and
`quic::transport::Config::limits` replaces `quic::Transport::max_streams`
(`limits.max_streams`). `Connection::set_limits` and `web::Session::set_limits` change a
running connection's limits, failing with `quic::LimitsError`.

### Smaller default windows ([#7624](https://github.com/moq-dev/moq/pull/7624))

`quic::transport::Config::default()` sets explicit flow control: 1024 streams of each
kind, a 4 MiB connection window, a 4 MiB stream window, and 4 MiB of unacknowledged
outgoing data, where 0.0.26 took noq's built-in windows. Set `limits` to change them. A
receive stream evicted to free a stuck connection window fails with `Error::Evicted`.

### The server config takes a rustls config ([#5312](https://github.com/moq-dev/moq/pull/5312))

`quic::server::Config` drops `identity`, `alpn`, and `client_auth` (and `ClientAuth`)
for one `tls: Arc<rustls::ServerConfig>`, and `Config::new` takes it. Build the rustls
config yourself, with its ALPNs and client verifier, on the provider described in
"Transport cryptography runs on the process's rustls provider".

### Client dials take a rustls config and a destination ([#7045](https://github.com/moq-dev/moq/pull/7045), [#8300](https://github.com/moq-dev/moq/pull/8300))

`quic::client::Config::new(peer, server_name)` is `Config::new(tls: Arc<rustls::ClientConfig>)`;
its `peer`, `server_name`, `alpn`, `verify`, `roots`, `system_roots`, and `identity` fields are
replaced by `tls`, which carries ALPNs, roots, verification, and the client certificate.
`quic::Identity` is removed. The destination moves to the call:
`client::connect(socket, &config, remote, server_name)` and
`Endpoint::connect(&config, remote, server_name)`.

### Transport cryptography runs on the process's rustls provider

QUIC reset and token keys and the TLS configs moq-uring builds use rustls' process-default
provider, installing rind as that default when none is installed. Build caller-supplied
rustls configs on `moq_crypto::provider::provider()` or `moq_tokio::crypto::provider()`,
or pin rind with `moq_crypto::provider::rind()`. A dial on a shared endpoint whose TLS
config was built on a different `Arc<CryptoProvider>` is refused; build dial configs from
`Endpoint::provider()`, or set `endpoint::Config::provider`. No wire format changes.

### `endpoint::Config` gains admission and reset settings ([#8003](https://github.com/moq-dev/moq/pull/8003), [#5910](https://github.com/moq-dev/moq/pull/5910), [#10066](https://github.com/moq-dev/moq/pull/10066))

`quic::endpoint::Config` gains `admission` (a `kuic_sock::admission::Admission`), `handshake`,
`reset_secret`, and `provider`, and is `#[non_exhaustive]`: start from `Config::default()` and
assign the fields you set.

### `quic::Error` no longer carries TLS and WebTransport failures ([#8167](https://github.com/moq-dev/moq/pull/8167))

`quic::Error::{Tls, Web, Http3}` are removed. WebTransport handshake and session failures are
`quic::web::Error` (with `web::HandshakeError`), which wraps a `quic::Error` as
`web::Error::Connection`.

### Datagrams take `send::Options`, and have their own error ([#5770](https://github.com/moq-dev/moq/pull/5770), [#5872](https://github.com/moq-dev/moq/pull/5872), [#10558](https://github.com/moq-dev/moq/pull/10558))

`quic::Connection::send_datagram` and `quic::web::Session::send_datagram` take the payload
and a `send::Options { group, priority }`, and never block; pass
`send::Options::default()` for an ungrouped datagram.

`quic::Connection::send_datagram` returns `quic::datagram::Error { TooLarge, Unsupported,
Connection }`, and `quic::send::Error` has no datagram variants. A lost connection is
`datagram::Error::Connection` with its reason. `quic::web::Session::send_datagram` reports a
session or application close as the close itself, `web::Error::Closed` (or `web::Error::Http3`
for an HTTP/3 code naming no WebTransport code), and any other connection loss as
`web::Error::Datagram`.

### QUIC early data is disabled

kuic no longer sends or accepts early data, including with caller-supplied rustls server configs.
The uring driver already returns established sessions, so no source migration is needed.
TLS session tickets still enable resumed 1-RTT handshakes.

### `udp::Transmit` is built with `Transmit::new` ([#6400](https://github.com/moq-dev/moq/pull/6400))

`udp::Transmit` gains `src_ip`, the local address a send leaves from, and is `#[non_exhaustive]`.
Replace `Transmit { to, len, segment, ecn }` with `Transmit::new(to, segment)` and set `ecn` (or `src_ip`) on the result.
Pass a received `Packet::dst_ip()` as `src_ip` to answer from the address the peer reached.
The buffer's length is the transmit's length.

### Timers run on `kio::clock`

The worker is a `kio::clock` backend, so its deadlines are `kio::clock::Instant`s instead of `std::time::Instant`s.
`Timer::set` takes an `Option<kio::clock::Instant>`.
Read the worker's time with `kio::clock::now()` inside it.

### `CID_LEN` is gone ([#5688](https://github.com/moq-dev/moq/pull/5688))

`quic::endpoint::CID_LEN` is removed; endpoints still issue 8-byte connection IDs, sharded or not.

### Smaller removals ([#8247](https://github.com/moq-dev/moq/pull/8247), [#5843](https://github.com/moq-dev/moq/pull/5843), [#10066](https://github.com/moq-dev/moq/pull/10066), [#10685](https://github.com/moq-dev/moq/pull/10685))

- The `moq_uring::url` re-export is removed; depend on `url` directly.
- `udp::Packet::payload_mut` and `segments` are removed; read the payload with `payload()`.
- `udp::Bound::Member` holds a `kuic_sock::shard::Socket`, since moq-sock is now kuic-sock.
- `Config` no longer implements `Clone`; build each worker's config with
  `Config::default()`, which is what a clone gave.
