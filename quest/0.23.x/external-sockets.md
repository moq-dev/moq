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
`handoff.supervise` and without breaking `runtime::Config::workers`,
`Relay::load(config)`, or `moq_tokio::worker::Workers::sockets()`. Multi-worker
socket vectors use the single per-worker `CidGenerator` callback seam from
`cid-generator.md` (receiving `(worker_index, None)`, never optional per-socket
metadata), fail loud if no generator is supplied, and turn `grease_quic_bit`
off on `io_uring`. Combining externally bound sockets with `handoff.socket`,
passing an empty worker vector or a mismatched explicit `Workers::Count`,
passing a single QUIC socket when worker mode is explicitly enabled (`Workers::Count` or `runtime.io_uring`), or supplying a socket
for a listener that the effective config does not enable fails loud at load.
Proven by integration tests passing pre-bound sockets across single-socket
tokio, multi-worker tokio (including `Workers::Count` with a TCP bind and
`listen.bind == None`), Linux `io_uring` workers (including `listen.bind ==
None`), and `--cluster-listen`.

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
  - Keep `moq_tokio::worker::Workers` and `Group` (and their existing
    infallible `sockets(&self) -> &kuic_sock::shard::Bound` accessors at
    `rs/moq-tokio/src/worker/group.rs`) unchanged for relay-managed
    `kuic-sock::shard` groups. Add a distinct additive worker group type
    (for example `ExternalWorkers` / `ExternalGroup` on Linux) sharing the
    internal `Worker` / `Member` / `Spawner` serving machinery to accept
    caller-supplied `Vec<std::net::UdpSocket>` paired with the per-worker
    `Fn(u16, Option<Shard>) -> Arc<dyn CidGenerator>` callback from
    `cid-generator.md` (invoked with `(worker_index, None)`; fail loud if the
    vector is empty, if sockets do not share one local address, or if no
    generator is supplied) in place of calling `kuic_sock::shard::bind`.
- **`moq-uring` and `rs/moq-relay/src/uring.rs`**:
  - Allow `io_uring` relay workers to accept caller-supplied
    `Vec<std::net::UdpSocket>` from the shared socket source paired with the
    same per-worker `CidGenerator` callback (invoked with `(worker_index, None)`;
    fail loud if empty, if sockets do not share one local address, or if no
    generator is supplied, and set `grease_quic_bit = false`) in place of
    binding a `kuic_sock::shard` group itself.
  - When external `io_uring` worker sockets are supplied, resolve the group's
    local address from those pre-bound sockets before checking `listen.bind`,
    so both `Config::check_runtime` (`rs/moq-relay/src/config.rs:416`) and
    `crate::uring::Workers::bind` (`rs/moq-relay/src/uring.rs:204`) accept
    default `listen.bind == None` with pre-bound `io_uring` sockets while
    keeping the explicit `listen.bind` requirement intact for relay-bound
    `io_uring` workers.
- **`moq-relay` (`rs/moq-relay/src/handoff.rs`, `rs/moq-relay/src/relay.rs`,
  `rs/moq-relay/src/config.rs`, `rs/moq-relay/src/runtime.rs`)**:
  - Decided 2026-12-28 (maintainer, `0.23` audit & roadmap plan, superseding the
    2026-12-01 `#[serde(skip)]` `Config` decision): ✅ attach every pre-bound
    socket programmatically on `Relay::builder(config)` from
    [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md)
    (rather than adding `#[serde(skip)]` socket fields onto `moq_relay::Config`),
    keeping `moq_relay::Config` pure serializable `PartialEq` data and
    eliminating cloneable take-once wrappers on `Config` (methods on
    `relay::Builder` for `quic` single `UdpSocket` or Linux worker
    `Vec<UdpSocket>`, `cluster` `UdpSocket`, `web_https`/`web_http`/`tcp`/
    `internal` `TcpListener`, and Unix `UnixListener`), leaving
    `runtime::Config::workers: Workers` unchanged. Any supplied socket left
    unconsumed still fails loud at load.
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
      successor, attaches `kuic-sock::shard` steering, and silently drops
      unconsumed predecessor sockets across config changes), the external
      source works cross-platform for single-socket UDP, TCP, and Unix
      listeners (with worker vectors Linux-only), skips fd exports and shard
      steering, sets sockets nonblocking consistently, never unlinks an
      externally bound Unix socket path (matching `Streams::unix` in
      `moq-tokio`), and fails loud in `Sockets::finish()` if any supplied
      external socket was not consumed by an enabled listener.
  - Listener-enablement checks follow each listener's **effective** config
    semantics rather than requiring an explicit bind field:
    - **QUIC worker vector** (`Role::Quic` with `Vec<UdpSocket>`): enabled
      under the effective worker configuration (both tokio workers, where
      `materialize_bind` in `rs/moq-tokio/src/worker/group.rs` serves QUIC
      even when `listen.bind == None` alongside a TCP or Unix bind, and
      `io_uring` workers, where the supplied sockets supply the local address
      even when `listen.bind == None`).
    - **Single-socket QUIC** (`Role::Quic` with a single `UdpSocket`): enabled
      when `!runtime.io_uring` and `runtime.workers` is `Workers::Shared` or
      `Workers::Auto` (settling `Workers::Auto` to `Workers::Shared`, just as
      `auto` already does for stream-only and QUIC-LB relays so Linux embedders
      do not have to set `runtime.workers = "shared"` once
      [default workers auto](/quest/0.23/relay-default-workers-auto.md) lands)
      and `config.listen.serves_quic()` is true. Passing a single QUIC socket
      when worker mode is explicitly enabled (`Workers::Count(_)` or
      `runtime.io_uring`), or when the relay is stream-only
      (`listen.bind == None` with a TCP or Unix bind), fails loud.
    - **Cluster QUIC** (`Role::Cluster`): enabled when
      `config.cluster.listen.server(&config.listen).is_some()`. TCP, Unix, web
      HTTP/HTTPS, and internal HTTP are enabled when their respective
      bind/listen options are set. Any supplied socket for a disabled listener
      remains unconsumed and fails loud in `Sockets::finish()`.
  - Keep `runtime::Config::workers: Workers` unchanged (no public API or
    serde/CLI break). When a worker socket vector of length `N` is supplied:
    - Empty vector (`N == 0`) -> fail loud.
    - `Workers::Shared` or `Workers::Auto` -> derive effective
      worker count `N` from the vector before running runtime validation
      (including `io_uring`), so embedders can pass a worker socket vector
      without having to set `runtime.workers`.
    - `Workers::Count(c)` -> require `c.get() == N`; fail loud on mismatch.
  - Also fail loud at load if a worker socket vector is supplied without a
    per-worker `CidGenerator`.
- **Release timing**: strictly semver-additive on `Relay::builder(config)` in
  `0.23.x` once [relay-programmatic-builder](/quest/0.23/relay-programmatic-builder.md)
  and [cid-generator](/quest/0.23/cid-generator.md) ship in `0.23.0`.
- **Tests**: integration tests supplying pre-bound `SO_REUSEPORT` sockets on
  single-socket tokio (including default `listen.bind == None` with
  `serves_quic() == true`, plus `--cluster-listen` and `--web-https-listen`),
  multi-worker tokio (including `Workers::Count(2)` with a TCP bind and
  `listen.bind == None`), and Linux `io_uring` workers (with `listen.bind ==
  None` alongside `Workers::Shared` and `Workers::Auto`, exercising the
  per-worker `CidGenerator` callback with `shard == None`), plus refusal tests
  for `handoff.socket` conflict, explicit `Workers::Count` mismatch, empty
  worker vector, single QUIC socket with explicit worker mode (`Workers::Count`
  or `runtime.io_uring`), missing
  per-worker `CidGenerator`, and a socket supplied for a disabled listener
  (single QUIC socket on a stream-only relay without QUIC workers, and unset
  `cluster.listen.bind`).

## Required

- [Move moq_relay programmatic hooks onto Relay::builder and type moq_crypto::tls::{Connect, Listen}](/quest/0.23/relay-programmatic-builder.md) - provides `Relay::builder(config)` where pre-bound sockets attach without `#[serde(skip)]` fields on `Config`
- [Composable CidGenerator](/quest/0.23/cid-generator.md) - provides the single per-worker `CidGenerator` seam paired with externally bound worker sockets

## Related

- [Default moq-relay runtime.workers to auto on Linux](/quest/0.23/relay-default-workers-auto.md) - sibling `0.23` quest; unset/`auto` workers settle to `Shared` for a single external QUIC socket
