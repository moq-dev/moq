# qmux

[QMux](https://datatracker.ietf.org/doc/draft-ietf-quic-qmux/) carries QUIC streams,
datagrams, and flow control over reliable transports. This crate uses
`kuic`'s stream state machine and speaks draft-02 by default, negotiating
with draft-01 and draft-00 peers.

Use `Session::connect` or `Session::accept` with a transport. The `tcp`, `tls`,
`unix`, and `ws` modules provide TCP, TLS, Unix socket, and WebSocket transports;
`transport::Stream` wraps another Tokio byte stream. Sessions implement
`kixel_net::transport::poll`, which `moq-net` runs over.

Every constructor returns the session with its `Driver`: one future that owns the
socket, reads and writes it, and runs the session's timers. Spawn it on any
executor, such as `tokio::spawn`; qmux spawns nothing and needs no Tokio runtime.

The default `native` feature enables the built-in transports, including `unix` on Unix hosts.
Set `default-features = false` to supply your own `transport::Transport` and clock.

See the [API reference](https://docs.rs/qmux) and the
[client and server examples](https://github.com/moq-dev/moq/tree/main/rs/qmux/examples).
`just rs test --manifest-path rs/qmux/Cargo.toml` runs its
protocol tests and compatibility checks with qmux 0.6.3.
