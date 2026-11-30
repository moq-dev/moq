# [M] qmux exposes its own session API

## Goal

`qmux` depends on no MoQ crate. It exposes its own session, stream, error,
and statistics types, and moq-tokio and moq-uring adapt them to
`moq_net::transport`, as they adapt kuic in their `quic/web` modules. QMux
sessions behave as they do today over TCP, TLS, and WebSocket.

## Plan

In 2026-11, qmux used `moq-net` only for `moq_net::transport`: it implements
`poll::Session`, `transport::Error`, and `WireSource` itself, and reads
`CloseKind`, `Address`, `KeepAlive`, and `MIN_RECEIVE_WINDOW`.

- qmux gets its own equivalents where it needs them (close kind, statistics,
  keepalive), and the adapters map them. A check that depends on moq-net's
  policy, such as the `MIN_RECEIVE_WINDOW` floor in `config.rs`, moves to the
  adapter.
- Keep qmux's fuzz targets and session tests on its own API, and move tests
  of the moq-net mapping to the adapters.
- Validation: moq-tokio's and moq-relay's QMux and WebSocket tests, and
  `just test interop --all`, since QMux carries moq-lite to browsers.

Public API: breaking for direct `qmux` users; moq-tokio's and moq-uring's
APIs are unchanged. Wire: none.
