# [M] Choose congestion control per connection in moq-tokio

## Goal

Applications choose congestion control per connection via `moq_tokio::server::Request::with_congestion` and `moq_tokio::Client::with_congestion` (taking `quic::CongestionControl`, including a `CongestionControl::custom(|init| ...)` closure helper), backed by `kuic::Connection::set_congestion` (mirrored on `moq-uring`), replacing held [moq-dev/moq#11059](https://github.com/moq-dev/moq/pull/11059)'s `Init::connection` tag.

## Plan

Settled 2026-12-12 (maintainer, `/quest-import` of [moq-dev/moq#11357](https://github.com/moq-dev/moq/issues/11357) after `quest advise` on [moq-dev/moq#11059](https://github.com/moq-dev/moq/pull/11059)):
- ✅ Expose per-connection `CongestionControl` directly on `server::Request::with_congestion` and `Client::with_congestion` (no redundant `quic_` prefix since only QUIC carries congestion control), plus a `CongestionControl::custom(|init| ...)` closure constructor so custom callers write no boilerplate `Factory` struct, while keeping `kongest::Factory` internally for `Init` (measured RTT, peer-clamped MTU, sim clock, seed), IP path migration, RFC 10069 multipath, Happy Eyeballs, and reconnects (rejected: dropping `Factory` for bare `Box<dyn Controller>` with `Controller::reset`/`rebuild`; landing PR #11059's `kongest::Init::connection` + `server::Link::connection` tag; keeping endpoint-wide factories only).

Implementation guidance:
1. **`kuic` (`rs/kuic`)**: add `pub fn set_congestion(&mut self, now: Instant, factory: Arc<dyn kongest::Factory + Send + Sync>)` on `kuic::Connection`. Update the connection's transport config factory without growing `Conn<R>`, and walk every path via `self.paths.for_each_mut` (matching `set_probe_target` at `rs/kuic/src/connection/mod.rs:1962-1972`): for each path, rebuild its active `data` and retained `prev` controllers using that path's measured RTT, current MTU, `now`, and a fresh RNG seed, reset pacing and delivery state, clear pre-swap congestion stamps on sent and lost packets across each present packet space (`spaces.has(...)`), keep pre-swap ACK/loss/ECN feedback from reaching the new controller, forward active probe target and negotiated ACK-frequency parameters, and wake transmit.
2. **`moq-tokio` and `moq-uring` drivers**: expose `set_congestion(&self, factory: Arc<dyn kongest::Factory + Send + Sync>)` mirroring `set_limits`, and make `Connection::probe(&self)` reflect the live controller's `bandwidth_probes()` dynamically instead of freezing `Option<Probe>` at connection creation so `moq_net` detects probe capability after a swap at `Handshake::ok()`.
3. **`CongestionControl` closure constructor (`rs/moq-tokio/src/quic.rs`)**: add `CongestionControl::custom(f: impl Fn(kongest::Init) -> Box<dyn kongest::Controller> + Send + Sync + 'static) -> Self`. Keep `kongest::Factory::build` unchanged so the change stays strictly additive.
4. **Server and client setters (`rs/moq-tokio`)**:
   - Add `server::Request::with_congestion(mut self, congestion: crate::quic::CongestionControl) -> Self`, applied to QUIC connections in `Request::ok()` alongside `set_limits` before `handshake.ok()` answers SETUP (documented no-op on stream/qmux transports).
   - Add `Client::with_congestion(mut self, congestion: crate::quic::CongestionControl) -> Self`, overriding the QUIC transport's congestion factory on that `Client` clone (documented no-op on non-QUIC transports) so every dial, Happy Eyeballs arm, GOAWAY handover, fallback probe, and reconnect starts with the chosen controller from packet 0.
5. **Tests and performance**:
   - `kuic` unit tests: `set_congestion` with in-flight and lost packets (old stamps and pre-swap spurious losses never reach the new controller), followed by IP migration rebuilding from the new factory.
   - `moq-tokio` integration tests: `Request::with_congestion` attaching per-session state without global correlation maps (including concurrent dials from one client socket and verifying probe-level detection updates when swapping between probing and non-probing controllers), plus `Client::with_congestion` across reconnects.
   - Run `nix develop --command just bench-kuic count` on an x86-64 Linux host to verify zero hot-path instruction regression (`rs/kuic/AGENTS.md`).

Public API: additive (`kuic::Connection::set_congestion`, `moq_tokio::quic::CongestionControl::custom`, `moq_tokio::server::Request::with_congestion`, `moq_tokio::Client::with_congestion`, and `moq_uring` driver `set_congestion`). Wire: none.

## Closes

- [#11357](https://github.com/moq-dev/moq/issues/11357)
