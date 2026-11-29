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
`handoff.supervise`. Multi-worker socket vectors use the single per-worker
`CidGenerator` callback seam from `cid-generator.md` (never optional
per-socket metadata), fail loud if no generator is supplied, and turn
`grease_quic_bit` off on `io_uring`. Combining externally bound sockets with
`handoff.socket`, passing an explicit `runtime.workers = "shared"` alongside a
worker socket vector, or passing a mismatched explicit `runtime.workers` count
fails loud at load. Proven by integration tests passing pre-bound sockets
across single-socket tokio, multi-worker tokio, `io_uring` workers (Linux),
and `--cluster-listen`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ externally bound sockets are
mutually exclusive with `handoff.socket`: fail loud at load if both are set
(rejected: combining external sockets with `handoff.socket`).

- **`moq-tokio` (`rs/moq-tokio/src/server.rs`, `rs/moq-tokio/src/worker.rs`)**:
  - Add `pub udp: Option<std::net::UdpSocket>` to `moq_tokio::server::Config`
    beside existing `streams: Streams` (avoiding collision with the existing
    `quic: crate::quic::Config` settings field), serving the caller's socket
    for single-socket QUIC when set (including for `--cluster-listen`).
  - Allow multi-worker tokio `Workers` to accept caller-supplied
    `Vec<std::net::UdpSocket>` paired with the per-worker
    `Fn(u16) -> Arc<dyn CidGenerator>` callback from `cid-generator.md` (fail
    loud if a worker socket vector arrives without a generator) in place of
    calling `moq_sock::shard::bind`.
- **`moq-uring` and `moq-relay/src/uring.rs`**:
  - Allow `io_uring` relay workers to accept caller-supplied
    `Vec<std::net::UdpSocket>` paired with the same per-worker `CidGenerator`
    callback (fail loud without one, and set `grease_quic_bit = false`) in
    place of binding a `moq_sock::shard` group itself.
- **`moq-relay` (`rs/moq-relay/src/relay.rs`, `rs/moq-relay/src/runtime.rs`)**:
  - Add an additive `#[non_exhaustive]` `Sockets` struct (default empty) with
    optional fields for `quic` (single socket or worker vec), `cluster`
    (`UdpSocket`), `web_https` (`TcpListener`), `web_http` (`TcpListener`),
    `tcp` (`TcpListener`), `unix` (`UnixListener`), and `internal`
    (`TcpListener`), and `Relay::load_with_sockets(config, sockets)` (leaving
    `Relay::load(config)` unchanged and additive).
  - Preserve whether `runtime.workers` was explicitly set in `runtime::Config`
    (distinguishing omitted `None` from explicit `Workers::Shared`) before
    running runtime validation when a worker socket vector of length `N` is
    supplied:
    - Omitted (`None`) or `Some(Workers::Auto)` -> derive worker count `N` from
      the vector before validating runtime settings (including `io_uring`).
    - `Some(Workers::Count(c))` -> require `c == N`; fail loud on mismatch.
    - `Some(Workers::Shared)` (explicit `workers = "shared"`) -> fail loud
      rather than silently starting `N` workers.
    - Empty worker vector (`N == 0`) -> fail loud.
  - Also fail loud at load if (a) `config.handoff.socket.is_some()` while any
    external socket is supplied, (b) an external socket is supplied for a
    listener whose matching config bind is unset (avoiding silently ignored
    sockets), or (c) a worker socket vector is supplied without a per-worker
    `CidGenerator`.
  - Never unlink an externally bound Unix socket path (matching `Streams::unix`
    in `moq-tokio`).
- **Tests**: integration tests supplying pre-bound `SO_REUSEPORT` sockets on
  single-socket tokio (`--listen` + `--cluster-listen` + `--web-https-listen`),
  multi-worker tokio, and Linux `io_uring` workers (with `runtime.workers`
  omitted and with `Workers::Auto`), plus refusal tests for `handoff.socket`
  conflict, explicit `workers = "shared"` with a worker vector, explicit
  `Workers::Count` mismatch, empty worker vector, missing per-worker
  `CidGenerator`, and unset bind mismatch.

## Required

- [Composable CidGenerator](/quest/m3/embedder-slots/cid-generator.md) - provides the single per-worker `CidGenerator` seam paired with externally bound worker sockets
