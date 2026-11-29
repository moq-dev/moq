# [M] Externally bound listener sockets for moq-tokio, moq-uring, and moq-relay

## Goal

Embedders of `moq-tokio`, `moq-uring`, and `moq-relay` can pass pre-bound
listener sockets (`std::net::UdpSocket`, `std::net::TcpListener`, and
`std::os::unix::net::UnixListener`) in place of letting the relay bind its own
ports, fed through `moq-relay`'s existing per-`Role` `handoff::Sockets` source
so every listener keeps one socket-sourcing path. Coverage includes
single-socket tokio QUIC (`--listen`), multi-worker tokio and `io_uring` QUIC
worker sockets (Linux), cluster QUIC (`--cluster-listen`), web HTTPS and HTTP
(`--web-https-listen`, `--web-http-listen`), plain TCP and Unix stream
listeners (`--listen-tcp-bind`, `--listen-unix-bind`), and the internal HTTP
listener (`--internal-listen`), without requiring `runtime.workers` or
`handoff.supervise` and without breaking `runtime::Config::workers` or
`Relay::load(config)`. Multi-worker socket vectors use the single per-worker
`CidGenerator` callback seam from `cid-generator.md` (receiving
`(worker_index, None)`, never optional per-socket metadata), fail loud if no
generator is supplied, and turn `grease_quic_bit` off on `io_uring`. Combining
externally bound sockets with `handoff.socket`, passing an empty worker vector
or a mismatched explicit `Workers::Count`, or supplying a socket for a listener
that the config does not enable fails loud at load. Proven by integration tests
passing pre-bound sockets across single-socket tokio, multi-worker tokio, Linux
`io_uring` workers, and `--cluster-listen`.

## Plan

Decided 2026-11-29 (maintainer, `/quest-plan`): ✅ externally bound sockets are
mutually exclusive with `handoff.socket`: fail loud at load if both are set
(rejected: combining external sockets with `handoff.socket`).

- **`moq-tokio` (`rs/moq-tokio/src/server.rs`,
  `rs/moq-tokio/src/worker/mod.rs`, `rs/moq-tokio/src/worker/group.rs`)**:
  - Add `pub udp: Option<std::net::UdpSocket>` to `moq_tokio::server::Config`
    beside existing `streams: Streams` (avoiding collision with the existing
    `quic: crate::quic::Config` settings field), serving the caller's socket
    for single-socket QUIC when set (including for `--cluster-listen`).
  - Allow multi-worker tokio `Workers` (`Workers::from_sockets` on Linux) to
    accept caller-supplied `Vec<std::net::UdpSocket>` paired with the
    per-worker `Fn(u16, Option<Shard>) -> Arc<dyn CidGenerator>` callback from
    `cid-generator.md` (invoked with `(worker_index, None)`; fail loud if the
    vector is empty or arrives without a generator) in place of calling
    `moq_sock::shard::bind`.
- **`moq-uring` and `rs/moq-relay/src/uring.rs`**:
  - Allow `io_uring` relay workers to accept caller-supplied
    `Vec<std::net::UdpSocket>` from the shared socket source paired with the
    same per-worker `CidGenerator` callback (invoked with `(worker_index, None)`;
    fail loud if empty or without a generator, and set `grease_quic_bit = false`)
    in place of binding a `moq_sock::shard` group itself.
- **`moq-relay` (`rs/moq-relay/src/handoff.rs`, `rs/moq-relay/src/relay.rs`,
  `rs/moq-relay/src/runtime.rs`)**:
  - Add an additive `#[non_exhaustive]` `Sockets` input struct (default empty)
    with optional fields for `quic` (single `UdpSocket` or Linux worker
    `Vec<UdpSocket>`), `cluster` (`UdpSocket`), `web_https` (`TcpListener`),
    `web_http` (`TcpListener`), `tcp` (`TcpListener`), `unix` (`UnixListener`
    on Unix), and `internal` (`TcpListener`), and
    `Relay::load_with_sockets(config, sockets)` (leaving `Relay::load(config)`
    and `runtime::Config::workers: Workers` unchanged and additive).
  - Unify socket sourcing inside `crate::handoff::Sockets` by adding an
    embedder-supplied source alongside the existing predecessor-handoff source,
    plus `Role::Cluster` and `Sockets::udp(role)` so single-socket QUIC and
    `--cluster-listen` flow through the same per-`Role` table as TCP, Unix,
    web, internal HTTP, and worker groups:
    - Every listener in `Relay::load_inner` keeps one socket-sourcing path, and
      mutual exclusion with `handoff.socket` holds by construction (if
      `config.handoff.socket.is_some()` while any external socket is supplied,
      fail loud before opening the handoff socket).
    - Unlike predecessor handoff (which is Linux-only, exports cloned fds for a
      successor, attaches `moq-sock::shard` steering, and silently drops
      unconsumed predecessor sockets across config changes), the external
      source works cross-platform for single-socket UDP, TCP, and Unix
      listeners (with worker vectors Linux-only), skips fd exports and shard
      steering, sets sockets nonblocking consistently, never unlinks an
      externally bound Unix socket path (matching `Streams::unix` in
      `moq-tokio`), and fails loud in `Sockets::finish()` if any supplied
      external socket was not consumed by an enabled listener.
  - Listener-enablement checks follow each listener's actual config semantics
    rather than requiring an explicit bind field:
    - QUIC (`Role::Quic`) is enabled whenever `config.listen.serves_quic()` is
      true (so default `listen` config with `listen.bind == None` and no stream
      listeners accepts a pre-bound QUIC socket or worker vector, while a
      stream-only config refuses one).
    - Cluster QUIC (`Role::Cluster`) is enabled when
      `config.cluster.listen.server(&config.listen).is_some()`; TCP, Unix, web
      HTTP/HTTPS, and internal HTTP are enabled when their respective
      bind/listen options are set. Any supplied socket for a disabled listener
      remains unconsumed and fails loud in `Sockets::finish()`.
  - Keep `runtime::Config::workers: Workers` unchanged (no public API or
    serde/CLI break). When a worker socket vector of length `N` is supplied:
    - Empty vector (`N == 0`) -> fail loud.
    - `Workers::Shared` (the default) or `Workers::Auto` -> derive worker count
      `N` from the vector before running runtime validation (including
      `io_uring`), so embedders can pass a worker socket vector without having
      to set `runtime.workers`.
    - `Workers::Count(c)` -> require `c.get() == N`; fail loud on mismatch.
  - Also fail loud at load if a worker socket vector is supplied without a
    per-worker `CidGenerator`.
- **Tests**: integration tests supplying pre-bound `SO_REUSEPORT` sockets on
  single-socket tokio (including default `listen.bind == None` with
  `serves_quic() == true`, plus `--cluster-listen` and `--web-https-listen`),
  multi-worker tokio, and Linux `io_uring` workers (with default
  `Workers::Shared` and with `Workers::Auto`, exercising the per-worker
  `CidGenerator` callback with `shard == None`), plus refusal tests for
  `handoff.socket` conflict, explicit `Workers::Count` mismatch, empty worker
  vector, missing per-worker `CidGenerator`, and a socket supplied for a
  disabled listener (including QUIC on a stream-only config and unset
  `cluster.listen.bind`).

## Required

- [Composable CidGenerator](/quest/m3/embedder-slots/cid-generator.md) - provides the single per-worker `CidGenerator` seam paired with externally bound worker sockets
