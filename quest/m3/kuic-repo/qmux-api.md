# [M] qmux exposes its own session API

## Goal

`qmux` no longer depends on `moq-net`; it keeps `moq-crypto` from crates.io
for the process-default TLS provider. It exposes its own session, stream,
error, and statistics types, and moq-tokio and moq-relay adapt them to
`moq_net::transport`, as moq-tokio adapts kuic in `quic/web`. QMux sessions
behave as they do today over TCP, TLS, WebSocket, and Unix sockets.

## Plan

In 2026-11, qmux used `moq-net` only for `moq_net::transport`: it implements
`poll::Session`, `transport::Error`, and `WireSource` itself, and reads
`CloseKind`, `Address`, `KeepAlive`, `Liveness`, `Wire`, `Metrics` (in
tests), and `MIN_RECEIVE_WINDOW`. moq-relay uses qmux sessions directly as
`poll::Session` (`src/websocket.rs`, `src/web.rs`, `src/shutdown.rs`, and its
tests), and moq-tokio builds them for TCP, WebSocket, and Unix sockets
(`src/unix.rs`).

- qmux gets its own equivalents where it needs them (close kind, statistics,
  keepalive), and the adapters map them. A check that depends on moq-net's
  policy, such as the `MIN_RECEIVE_WINDOW` floor in `config.rs`, moves to the
  adapter.
- Keep qmux's fuzz targets and session tests on its own API, and move tests
  of the moq-net mapping to the adapters.
- Validation: moq-tokio's and moq-relay's QMux, WebSocket, and Unix-socket
  tests, and
  `just test interop --all`, since QMux carries moq-lite to browsers.

Public API: breaking for direct `qmux` users; moq-tokio's and moq-relay's
APIs are unchanged. Wire: none.
