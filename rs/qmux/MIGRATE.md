# Migrating qmux

How to update your code for each breaking change, newest first.

## 0.7 -> 0.8

### Cargo features are gone ([#8852](https://github.com/moq-dev/moq/pull/8852))

The `tcp`, `tls`, `uds`, `ws`, and `wss` features, and the default set, are removed: every
transport always compiles, and `unix` exists on Unix. Drop `features = [...]` and
`default-features = false` from the `qmux` dependency, or Cargo fails to resolve it.

### A session runs on a driver you spawn ([#7494](https://github.com/moq-dev/moq/pull/7494), [#10684](https://github.com/moq-dev/moq/pull/10684))

qmux no longer spawns tasks. Every entry point (`Session::connect`/`accept`,
`tcp::connect`/`accept`, `unix::connect`/`accept`, `tls::Client::connect`,
`tls::Server::accept`, `ws::Client::connect`, `ws::Server::accept`, and
`ws::Upgraded::connect`/`accept`) returns `(Session, Driver<_>)`. Spawn the driver, or the
session makes no progress:

```rust
let (session, driver) = qmux::tcp::connect(addr, qmux::Config::default()).await?;
tokio::spawn(driver);
```

The driver names its transport: `Driver<transport::Stream<TcpStream>>` (or `UnixStream`) for
TCP and Unix, `Driver<tls::Transport>` for TLS, `Driver<ws::Transport<T>>` for
`ws::Upgraded` and `ws::Server`, and `Driver<ws::Dialed>` for `ws::Client`. None of them names
a tokio-rustls or tungstenite type.

`transport::Stream` now requires `T: Unpin`; box a `!Unpin` stream.

### Sessions implement moq-net's poll traits ([#6231](https://github.com/moq-dev/moq/pull/6231))

qmux moved into the moq repository and runs on kuic's stream state machine.
`Session`, `SendStream`, and `RecvStream` implement `moq_net::transport::poll` in place of
`web_transport_trait`.
Import `moq_net::transport::poll::{Session as _, SendStream as _, RecvStream as _}` and use its `open_uni`, `accept_uni`, `write_buf`, `read_chunk`, `close`, and `closed`.
Streams opened with the same `SendGroup` share a scheduling group. Set a stream's priority
through its group (`poll::Session::send_group`, whose result is optional) in place of
web-transport-trait's `set_priority`.

### Framing belongs to session establishment, and flow control is one `Limits`

Wrap byte streams with `transport::Stream::new(io)` and pass the sole `Config` to
`Session::connect` or `Session::accept`; wrapping no longer starts I/O, and
`transport::StreamReader` and `StreamWriter` are gone. A custom `Transport` is poll-based:
implement `bind(&Config)`, `poll_recv`, `poll_ready`, `send`, `poll_flush`, and
`poll_close` in place of `split` and the `Writer`/`Reader` traits.
Replace `tcp::Config` and `uds::Config` builders with `tcp::connect(addr, config)`,
`tcp::accept(stream, config)`, `unix::connect(path, config)`, and
`unix::accept(stream, config)`. Set version, protocol, handshake timeout, and flow
control on that one `Config`. TLS and WebSocket retain `with_session_config`.

Flow control moves into `Config::limits`, a `qmux::Limits` whose windows and stream count
are `Option<NonZeroU64>` (`None` takes the default): `max_data` becomes
`limits.receive_window`, the three `max_stream_data_*` windows become one
`limits.stream_receive_window`, and `max_streams_bidi` and `max_streams_uni` become one
`limits.max_streams`, applied to each direction (take the larger if they differed). A
stream count past 2^60 or a window past a QUIC varint fails with `Error::Limits`. QMux never
paces, so a `limits.send_rate` or `receive_rate` cap fails with `Error::InvalidConfig`; leave
them unset.
`max_idle_timeout` (milliseconds) becomes `idle_timeout: Option<Duration>`.
Set `max_datagram_frame_size` to `Some(bytes)` or `None` to disable it; `Some(0)` is
refused.

Replace `ALPNS` with `Version::ALL.iter().map(|version| version.alpn())`. Replace
`Config::negotiated` with `Config::new(version)` and set `protocol` to
`Protocol::Negotiated(name)` when appropriate.

### `RecvStream` leases its reads and their credit ([#5878](https://github.com/moq-dev/moq/pull/5878), [#7624](https://github.com/moq-dev/moq/pull/7624))

`RecvStream` implements moq-net's lease-based `poll::RecvStream`: read with `read_chunk` or
`poll_lease` in place of web-transport-trait's `read`. A lease (`RecvLease`) keeps its bytes'
connection credit until `Lease::release`, so `Config::limits.receive_window` bounds what
incomplete messages hold together. When they fill it and no reader can progress, the
lowest priority stream is evicted and its next lease fails with `Error::Evicted`;
`RecvStream::poll_reset` completes with `Error::Evicted` too, so a reader that stopped
reading still learns of it. A `receive_window` below moq-net's
`transport::MIN_RECEIVE_WINDOW` (1 MiB) is refused with `Error::ReceiveWindowTooSmall`,
and a lease past the window fails with `Error::LeaseTooLarge`. `Session::set_limits`
changes the windows and stream counts of a running session.

### `Config` timers are optional ([#6231](https://github.com/moq-dev/moq/pull/6231))

`idle_timeout` (formerly `max_idle_timeout`, milliseconds), `handshake_timeout`, and
`rtt_interval` become `Option<Duration>`, with `None` disabling each; `Some(Duration::ZERO)`
is refused with `Error::InvalidConfig`. Set `Config::handshake_timeout` before passing it
to the TCP or Unix entry point.

### The legacy `webtransport` wire format is gone ([#6231](https://github.com/moq-dev/moq/pull/6231))

`Version::WebTransport`, `Version::is_qmux`, and the `webtransport` entry in `ALPNS` are removed, as is the WebSocket server's fallback to it when a client offers no subprotocol.
Every peer must speak QMux draft-00, 01, or 02; a WebSocket client must offer a supported version's `Version::alpn()` (or a `qmux-NN.<protocol>` subprotocol).

### `ws::Upgraded` takes the raw connection and the negotiated subprotocol ([#6231](https://github.com/moq-dev/moq/pull/6231), [#8300](https://github.com/moq-dev/moq/pull/8300))

`Upgraded::new(ws)` and `with_alpn(alpn)` merge into `Upgraded::new(io, alpn)`, where `io`
is the raw upgraded connection (`AsyncRead + AsyncWrite + Unpin`) holding only WebSocket
frames; qmux runs the WebSocket framing itself, so don't wrap it in a
`WebSocketStream`. `Upgraded::connect` and `accept` return once the peer's
transport parameters arrive, and return `Result<(Session, Driver<_>), Error>`, refusing a
subprotocol that names no QMux version with `Error::InvalidProtocol`.

### WebSocket builders name no tungstenite type, and keep-alive follows the session ([#8247](https://github.com/moq-dev/moq/pull/8247), [#8300](https://github.com/moq-dev/moq/pull/8300), [#10130](https://github.com/moq-dev/moq/pull/10130))

- `ws::tokio_tungstenite` and `ws::tungstenite` re-exports are removed. Depend on
  `tokio-tungstenite` directly if you still need it.
- `ws::Client::with_config` and `ws::Server::with_config` (a tungstenite
  `WebSocketConfig`) are removed.
- `ws::Client::with_connector(tokio_tungstenite::Connector)` is
  `ws::Client::with_tls(Arc<rustls::ClientConfig>)`.
- `ws::KeepAlive` and `with_keep_alive` on `ws::Client`, `ws::Server`, and `ws::Upgraded`
  are removed. Drop the call. A `qmux-00` session pings at the WebSocket layer on its own,
  probing at 3/10 of `Config::idle_timeout` (or at `limits.ping_interval`) and closing after
  `idle_timeout` without a frame; drafts 01 and later carry their own probe and idle timeout
  and send no WebSocket Ping.

### `tls::Server` builds its ALPN list itself ([#9931](https://github.com/moq-dev/moq/pull/9931))

`tls::Server` ignores the `rustls::ServerConfig`'s `alpn_protocols` and builds them from
`with_protocol(alpn, &[version])` / `with_protocols(...)` (plus `require_protocol()`), as
`ws::Server` does. With none set, it accepts only the bare `qmux-0X` ALPNs. Move ALPNs you set
on the rustls config to those builders.

### TLS runs on the process's rustls provider, and `wss://` uses the platform verifier

A default `wss://` connection verifies the server through `rustls-platform-verifier` (the
OS trust store) instead of tokio-tungstenite's native roots; on Android, initialize
`rustls-platform-verifier` first, or pass your own config with `ws::Client::with_tls`.
Its TLS config is built on rustls' process-default provider, and rind is installed as
that default when none is. Install another provider before building any MoQ config if you
want it. Build caller-supplied TLS configs on `moq_crypto::provider::provider()` (or
`moq_tokio::crypto::provider()`), or on `moq_crypto::provider::rind()` to pin rind.
No QMux or WebSocket wire format changes.

### `Error` carries plain codes ([#6231](https://github.com/moq-dev/moq/pull/6231))

`Error::ConnectionClosed { code, reason }` is `Error::ApplicationClosed { code, reason }`.
It, `ConnectionReset`, `StreamReset`, and `StreamStop` carry `u64` codes in place of
`VarInt`. `InvalidFrameType`, `InvalidStreamId`, `DuplicateParam`, `Short`, and
`UnexpectedProtocols` are removed: malformed input surfaces as `FrameEncoding`,
`ProtocolViolation`, or `TransportParameter`. `DatagramTooLarge`, `Evicted`,
`ReceiveWindowTooSmall`, `LeaseTooLarge`, and `Limits` are new, and `InvalidConfig`
reports a configuration the session cannot run with, such as a zero timer. `Error::WebSocket` wraps an
opaque `qmux::WebSocketError` instead of a tungstenite error.

### In-band negotiation without a common protocol fails ([#6231](https://github.com/moq-dev/moq/pull/6231))

With `Protocol::Negotiate`, a peer that offers none of your protocols now fails the handshake with `Error::TransportParameter` instead of connecting with `protocol() == None`.
Use `Protocol::None` on a session that must connect without an application protocol.

### `StreamId` and `StreamDir` are no longer exported ([#6231](https://github.com/moq-dev/moq/pull/6231))

Stream identity is internal to kuic's state machine; nothing in the public API takes one.

### `TcpStats` is replaced by `tcp::stats` ([#6855](https://github.com/moq-dev/moq/pull/6855), [#10684](https://github.com/moq-dev/moq/pull/10684))

`qmux::TcpStats` is removed. `qmux::tcp::stats(&stream)`, given a tokio `TcpStream`, returns
the same statistics as an `Option<SharedSocketStats>` on every platform: `Some` on Linux and
macOS, `None` elsewhere.
