# [M] Externally bound listener sockets for moq-tokio, moq-uring, and moq-relay

## Goal

Embedders of `moq-tokio`, `moq-uring`, and `moq-relay` can pass pre-bound
listener sockets (`std::net::UdpSocket`, `std::net::TcpListener`, and
`std::os::unix::net::UnixListener`) in place of letting the relay bind its own
ports, covering single-socket tokio QUIC (`--listen`), multi-worker tokio and
`io_uring` QUIC worker sockets, cluster QUIC (`--cluster-listen`), web HTTPS
and HTTP (`--web-https-listen`, `--web-http-listen`), plain TCP and Unix stream
listeners (`--listen-tcp-bind`, `--listen-unix-bind`), and the internal HTTP
listener (`--internal-listen`), without requiring `runtime.workers` or
`handoff.supervise`. Combining externally bound sockets with `handoff.socket`
fails loud at load, and mismatched worker socket counts fail loud at load.
Proven by integration tests passing pre-bound sockets across single-socket
tokio, multi-worker tokio, `io_uring` workers (Linux), and `--cluster-listen`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ externally bound sockets are
mutually exclusive with `handoff.socket`: fail loud at load if both are set
(rejected: combining external sockets with `handoff.socket`).

- **`moq-tokio` (`rs/moq-tokio/src/server.rs`, `rs/moq-tokio/src/worker.rs`)**:
  - Add `pub quic: Option<std::net::UdpSocket>` to `moq_tokio::server::Config`
    beside existing `streams: Streams` (`tcp`, `unix`), serving the caller's
    socket for single-socket QUIC when set (including for `--cluster-listen`).
  - Allow multi-worker tokio `Workers` to accept caller-supplied
    `Vec<std::net::UdpSocket>` (with optional per-socket shard metadata or
    `CidGenerator`) in place of calling `moq_sock::shard::bind`.
- **`moq-uring` and `moq-relay/src/uring.rs`**:
  - Allow `io_uring` relay workers to accept caller-supplied
    `Vec<std::net::UdpSocket>` in place of binding a `moq_sock::shard` group
    itself.
- **`moq-relay` (`rs/moq-relay/src/relay.rs`)**:
  - Add an additive `#[non_exhaustive]` `Sockets` struct (default empty) with
    optional fields for `quic` (single socket or worker vec), `cluster`
    (`UdpSocket`), `web_https` (`TcpListener`), `web_http` (`TcpListener`),
    `tcp` (`TcpListener`), `unix` (`UnixListener`), and `internal`
    (`TcpListener`), and `Relay::load_with_sockets(config, sockets)` (leaving
    `Relay::load(config)` unchanged and additive).
  - When a caller supplies a worker socket vector and `runtime.workers` is
    unset, derive the worker count from the supplied vector before running
    runtime config validation (so multi-worker tokio and `io_uring` select
    their worker mode automatically without requiring a redundant
    `runtime.workers` flag). Fail loud at load if (a)
    `config.handoff.socket.is_some()` while any external socket is supplied,
    (b) an external socket is supplied for a listener whose matching config
    bind is unset (avoiding silently ignored sockets), (c) an explicit
    `runtime.workers` disagrees with the supplied worker socket vector's
    length, or (d) an empty worker socket vector is supplied.
  - Never unlink an externally bound Unix socket path (matching `Streams::unix`
    in `moq-tokio`).
- **Tests**: integration tests supplying pre-bound `SO_REUSEPORT` sockets on
  single-socket tokio (`--listen` + `--cluster-listen` + `--web-https-listen`),
  multi-worker tokio, and Linux `io_uring` workers (including with
  `runtime.workers` unset so the count derives from the socket vector), plus
  refusal tests for `handoff.socket` conflict, unset bind mismatch, empty
  worker vector, and explicit `runtime.workers` count mismatch.
