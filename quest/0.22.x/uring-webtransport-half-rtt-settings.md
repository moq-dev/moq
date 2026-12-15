# [M] Emit server 0.5-RTT HTTP/3 SETTINGS in moq-uring

## Goal

`moq-uring`'s WebTransport server queues its HTTP/3 `SETTINGS` as 0.5-RTT data, in its first 1-RTT flight, as `moq-tokio`'s does since [moq-dev/moq#11577](https://github.com/moq-dev/moq/pull/11577), so a browser or native WebTransport client reaching a `moq-relay` on the io_uring path sends its `CONNECT` the moment its handshake completes, saving one startup RTT. `CONNECT` and auth admission stay gated on handshake completion; client 0-RTT stays disabled.

## Plan

- `moq-uring`'s endpoint hands a connection to `accept` only once its handshake completes (`rs/moq-uring/src/quic/driver/endpoint.rs`), and `moq-relay`'s `serve_connection` (`rs/moq-relay/src/uring.rs`) then runs `moq_uring::quic::web::Request::accept`, which writes `SETTINGS` a full round trip after `kuic` could have sent them.
- Hand the connection over once its handshake data (ALPN, SNI) is known, write `SETTINGS` on an `h3` connection at once, and await handshake completion before reading `CONNECT`, the peer identity, or the raw-QUIC session, mirroring `Connecting::into_half_rtt` and `web::Request::accept` in `moq-tokio`. `kuic` needs no change: its `tests::server_half_rtt_data` pins the 0.5-RTT send.
- Verify with an RTT-counting test like `moq-tokio`'s `sim_client::webtransport_startup` (WebTransport connects one RTT after raw QUIC, not two), run on Linux.

## Hosts

- linux

## Related

- [Answer a lite-07 client’s first ANNOUNCE_REQUEST without waiting for AUTH_OK](/quest/0.22.0/lite-answer-before-auth-verdict.md) - another startup RTT
