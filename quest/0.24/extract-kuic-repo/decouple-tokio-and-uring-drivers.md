# [M] Decouple Tokio and io_uring QUIC/WebTransport drivers from moq-tokio and moq-uring

## Goal

Establish clean, MoQ-free crate boundaries inside `moq-dev/moq` for `kuic-tokio` (minimal raw async Tokio QUIC driver + `tokio::io::{AsyncRead, AsyncWrite}` + `poll_*`/`sim`), `web-transport-kuic` (HTTP/3 WebTransport over `kuic-tokio` implementing `web-transport-trait`), and `kuic-uring` (generic Linux `io_uring` UDP + QUIC/WebTransport runtime), leaving `moq-tokio` and `moq-uring` as thin MoQ/application wrappers over them with zero `moq-net` or `kixel-net` dependencies inside the extracted drivers.

Non-goals: moving files out of `moq-dev/moq` yet; adding extra high-level convenience builders or standalone examples to `kuic-tokio` beyond `kuic-crypto` and `web-transport`; regressing `moq-tokio` or `moq-uring` benchmark latency or CPU.

## Plan

Because the epic [README](/quest/0.24/extract-kuic-repo/README.md) requires [quic-sansio-driver](/quest/0.23.x/quic-sansio-driver.md), [quic-multipath](/quest/0.23.x/quic-multipath/README.md), and [relay-fast-path](/quest/0.23.x/relay-fast-path/README.md), inspect the landed post-`0.23.x` driver layout first:

1. **Ensure `rs/kuic` itself has zero `kixel-net` or `moq-net` dependencies**:
   - If [quic-sansio-driver](/quest/0.23.x/quic-sansio-driver.md) landed a `kixel_net::transport::poll::Session` adapter behind a `transport`/`kixel-net` feature inside `rs/kuic`, move that `kixel-net` adapter out of `rs/kuic` into a `moq`-side crate (e.g., `rs/moq-tokio` or a thin runtime-free `moq`-side adapter crate for `moq-net` / `kixel-ai/rust2`), and expose `web-transport-trait` inside `kuic` / `web-transport-kuic` instead.
   - Verify `cargo tree -p kuic --all-features` has zero `kixel-net` or `moq-net` dependencies (only `kio`, `kongest`, and `moq-crypto` from the workspace).
2. **Decouple Tokio QUIC driver (`rs/moq-tokio/src/quic/driver/`) for `kuic-tokio`**:
   - Remove remaining `crate::` ties inside `quic::driver` (`crate::runtime::Spawner`, `crate::runtime::udp_socket`, `crate::panic::isolate`, `crate::quic::Metrics`, `crate::server::RemoteAddr`, `crate::crypto::Sha256`) by moving the small runtime/metrics/socket helpers into the driver boundary and taking crypto primitives from `moq-crypto` (soon `kuic-crypto`).
   - Keep the driver surface lean and general-purpose: raw async endpoint/connection/stream/datagram APIs, `tokio::io::{AsyncRead, AsyncWrite}` on streams, `poll_*` hooks, and optional `sim` (`kio` deterministic network simulation), without adding speculative high-level builders.
3. **Decouple WebTransport-over-kuic (`rs/moq-tokio/src/quic/web/`) for `web-transport-kuic`**:
   - Move `moq_net::transport::poll::*` / `moq_net::transport::Error` trait impls out of `quic::web` into a thin adapter in `moq-tokio` (wrapping `web::Session`, `web::send::Stream`, `web::recv::Stream`).
   - Implement `web-transport-trait` (async and `poll` traits) directly on `quic::web` and build its ergonomic client/server TLS setup on `moq-crypto` (soon `kuic-crypto`).
4. **Decouple generic `io_uring` QUIC/WebTransport engine (`rs/moq-uring/src/`) for `kuic-uring`**:
   - Split the `moq_net::transport::poll::*`, `moq_net::transport::{Wire, Probe, ReceiveWindow, Metrics, CloseKind}`, `moq_net::bandwidth::Rate`, and `moq_net::server::DEFAULT_TIMEOUT` glue out of `rs/moq-uring/src/quic/` into a thin MoQ adapter layer.
   - Confirm the generic `io_uring` `Worker`, `Timer`, `udp::Socket`, `quic::{Endpoint, Connection}`, and `quic::web` core compiles with zero `moq-net` or `kixel-net` dependencies (only `kio`, `kuic`, `kuic-sock`, `kongest`, `moq-crypto`, `io-uring`, `web-transport-proto`, and `web-transport-trait`).
5. **Verify**: run `cargo tree -p kuic --all-features`, `just rs fast kuic`, `just rs fast moq-tokio`, `just rs fast moq-uring`, `just rs fast moq-relay`, `just test interop --all`, and `just ci`.

Public API: additive/internal prep in `0.24` (preserving `moq-tokio` and `moq-uring`'s MoQ session behavior). Wire: none.

## Related

- [Spike: unified sans-IO QUIC and HTTP/3 WebTransport engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - if landed, provides the shared sans-IO driver + HTTP/3 WebTransport core beneath `kuic-tokio` and `kuic-uring`
- [Decouple moq-crypto and qmux from moq-specific dependencies](/quest/0.24/extract-kuic-repo/decouple-crypto-and-qmux.md) - sibling decoupling prep
- [moq-dev/web-transport#753](https://github.com/moq-dev/web-transport/issues/753) - cross-repo `kuic-tokio` and `kuic-uring` tracking
- [moq-dev/web-transport#754](https://github.com/moq-dev/web-transport/issues/754) - cross-repo `web-transport-kuic` tracking
