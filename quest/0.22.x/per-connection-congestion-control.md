# [M] Choose congestion control per connection in moq-tokio

## Goal

Applications choose congestion control per connection via `moq_tokio::server::Request::with_congestion` and `moq_tokio::Client::with_congestion` (taking `quic::CongestionControl`, including a `CongestionControl::custom(|init| ...)` closure helper), backed by `kuic::Connection::set_congestion` (mirrored on `moq-uring`), replacing held [moq-dev/moq#11059](https://github.com/moq-dev/moq/pull/11059)'s `Init::connection` tag.

## Plan

Settled 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11357](https://github.com/moq-dev/moq/issues/11357) after `quest advise` on [moq-dev/moq#11059](https://github.com/moq-dev/moq/pull/11059)):
- ✅ Expose per-connection `CongestionControl` directly on `server::Request::with_congestion` and `Client::with_congestion` (no redundant `quic_` prefix since only QUIC carries congestion control), plus a `CongestionControl::custom(|init| ...)` closure constructor so custom callers write no boilerplate `Factory` struct, while keeping `kongest::Factory` internally for `Init` (measured RTT, peer-clamped MTU, sim clock, seed), IP path migration, RFC 10069 multipath, Happy Eyeballs, and reconnects (rejected: dropping `Factory` for bare `Box<dyn Controller>` with `Controller::reset`/`rebuild`; landing PR #11059's `kongest::Init::connection` + `server::Link::connection` tag; keeping endpoint-wide factories only).

Implementation guidance:
1. **`kuic` (`rs/kuic/src/connection/mod.rs`, `forward.rs`)**: add `pub fn set_congestion(&mut self, now: Instant, factory: Arc<dyn kongest::Factory + Send + Sync>)` on `kuic::Connection`: call `self.observe_congestion(now, true)`, stop `Timer::Pacing`, update `Arc::make_mut(&mut self.config).congestion = factory` (zero size increase on `Conn<R>`), build the replacement controller with `Init` using `now`, `self.path.current_mtu()`, `self.path.rtt.get()`, and `self.rng.random()`, reset `self.path.delivery = congestion::Delivery::default()`, clear `info.congestion = None` across all `spaces[space].sent_packets` and `lost.congestion_path = None` across `spaces[space].lost_packets` (also rebuild `prev_path`'s controller when `prev_path` is `Some`), forward `self.bandwidth_probe.target()` and any negotiated `ack_frequency` parameters, and call `self.streams.waits.wake_transmit()`.
2. **`moq-tokio` and `moq-uring` drivers (`rs/moq-tokio/src/quic/driver/connection.rs`, `rs/moq-uring/src/quic/driver/connection.rs`)**: expose `set_congestion(&self, factory: Arc<dyn kongest::Factory + Send + Sync>)` mirroring `set_limits`, and stop freezing `probe: Option<moq_net::transport::Probe>` at connection creation (hold `probe` unconditionally and gate `Connection::probe(&self)` on `bandwidth_probes()` so `moq_net`'s `ProbeLevel::detect` at `Handshake::ok()` reflects a swapped controller).
3. **`CongestionControl` closure constructor (`rs/moq-tokio/src/quic.rs`)**: add `CongestionControl::custom(f: impl Fn(kongest::Init) -> Box<dyn kongest::Controller> + Send + Sync + 'static) -> Self` wrapping a private `FnFactory` implementing `kongest::Factory`. Keep `kongest::Factory::build` unchanged so the change stays strictly additive.
4. **Server and client setters (`rs/moq-tokio/src/server.rs`, `client.rs`, `quic/backend.rs`)**:
   - Add `Request::with_congestion(mut self, congestion: crate::quic::CongestionControl) -> Self`, stored on `Request` and applied to `Under::Quic` in `Request::ok()` alongside `set_limits` before `handshake.ok()` answers SETUP (documented no-op on `Under::Qmux`).
   - Add `Client::with_congestion(mut self, congestion: crate::quic::CongestionControl) -> Self`, overriding `self.quic`'s `transport.congestion` on that `Client` clone (cloning `quic::Client` with updated `transport.congestion`; no-op when `self.quic` is `None` or on non-QUIC URLs) so every dial, Happy Eyeballs arm, GOAWAY handover, fallback probe, and reconnect starts with the chosen controller from packet 0.
5. **Tests and performance**:
   - `kuic` unit tests: `set_congestion` with in-flight and lost packets (verifying old stamps never reach the new controller and spurious loss of pre-swap packets never calls `on_spurious_loss`), followed by IP migration rebuilding from the new factory.
   - `moq-tokio` integration tests: `Request::with_congestion` attaching per-session state with no global map (including concurrent dials from one client socket and verifying `ProbeLevel` flips when swapping between probing and non-probing controllers), plus `Client::with_congestion` across reconnects.
   - Run `nix develop --command just bench-kuic count` on an x86-64 Linux host to verify zero hot-path instruction regression (`rs/kuic/AGENTS.md`).

Public API: additive (`kuic::Connection::set_congestion`, `moq_tokio::quic::CongestionControl::custom`, `moq_tokio::server::Request::with_congestion`, `moq_tokio::Client::with_congestion`, and `moq_uring` driver `set_congestion`). Wire: none.

## Closes

- [#11357](https://github.com/moq-dev/moq/issues/11357)
