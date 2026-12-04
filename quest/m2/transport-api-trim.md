# [S] Trim driver datagram errors, simulator config, and CONNECT builders

## Goal

`moq-tokio` and `moq-uring` ship 0.22 with datagram errors split from stream errors, a simulator client config that cannot hold two conflicting choices, and one way to set each WebTransport CONNECT field, with `reject` able to send headers.

## Plan

Decided 2026-12-03 (maintainer, 0.22 API review https://github.com/moq-dev/moq/pull/10380, decisions 9, 12, 13), each the review's recommendation:

- ✅ **9.** Each driver returns its own `datagram::Error { TooLarge, Unsupported, Connection(..) }`, mirroring kuic's split, in place of datagram variants on [`moq_uring::quic::send::Error`](/rs/moq-uring/src/quic/driver/send.rs) and `moq-tokio`'s copy (`rs/moq-tokio/src/quic/driver/send.rs`). Both `send_datagram`s (`quic/driver/connection.rs`) map kuic's `ConnectionLost` explicitly instead of to `Unsupported` through a catch-all; add a test for that mapping and update `rs/moq-tokio/MIGRATE.md` and `rs/moq-uring/MIGRATE.md`, whose datagram error lines are already stale. Rejected: fixing only the mapping; returning `kuic::datagram::Error` directly.
- ✅ **12.** [`moq_tokio::client::Config`](/rs/moq-tokio/src/client.rs)'s mutually exclusive `sim` and `network` become one field holding an enum (host or network), deleting `Error::SimAndNetwork`; `moq-relay`'s cluster options (`rs/moq-relay/src/cluster.rs`) take the same shape. Behind `test-support`. Rejected: letting `network` win; keeping the runtime refusal.
- ✅ **13.** Remove `ConnectRequest::with_protocols`/`with_header`/`with_headers` (no non-test caller; `rs/moq-tokio/src/quic/web/message.rs` and the `moq-uring` copy), and make `web::Request::reject` (`rs/moq-tokio/src/quic/web/server.rs`, `rs/moq-uring/src/quic/web.rs`) take `impl Into<ConnectResponse>`, refusing a non-4xx/5xx status, so it can send headers such as `Retry-After`, updating the `reject` steps in both crates' `MIGRATE.md`. Rejected: builders removed with `reject(http::StatusCode)`; keeping both.

`moq-uring` is Linux-only: build and test it on Linux.

Public API: breaking for `moq-tokio` and `moq-uring` (datagram send error type, `web::Request::reject`, removed builders) and `test-support` config; each Impact line names the migration. Sync: Rust only; JS has no counterpart and no FFI or binding exposes these.
