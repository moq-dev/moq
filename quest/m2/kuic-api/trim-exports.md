# [S] Hide zero-caller kuic exports and unused quinn-inherited config knobs

## Goal

Every zero-caller public export, method, and unused quinn-inherited config knob in `kuic` is made `pub(crate)` (and `transport::Config::mtu` is simplified to `pub mtu_discovery: bool`) before `kuic 0.1.0` publishes, keeping `kuic`'s protocol behavior and internal tests intact while minimizing the API frozen at `0.1.0`.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan` of batched QUIC I/O and the `kuic` 0.1 API audit):

- ✅ Hide both zero-caller exports/methods and unused quinn-inherited config knobs behind `pub(crate)` (including collapsing `transport::Config::mtu: Option<mtu::Config>` to `mtu_discovery: bool`) in `m2` (rejected: hiding exports/methods only; keeping all public).
- ✅ Keep the existing kuic Retry API so the QUIC Interop Runner and `moq-tokio::quic::driver::Incoming::validate_address` continue to use it (rejected: a new kuic address-validation operation hiding Retry). [Maintainer decision, 2026-12-02](https://github.com/moq-dev/moq/pull/10379#issuecomment-7362050328).

Items to hide (all verified with 0 production MoQ callers; keep `pub(crate)` so `kuic`'s own protocol support and tests stay intact):

- **Top-level re-exports (`rs/kuic/src/lib.rs`):**
  - `SpaceId`
  - `Datagram`
  - `FrameType` (make `TransportError.frame` `pub(crate)`; `TransportError`'s `Display` output stays unchanged)
  - `Version` and `client::Config::version` (single-variant `V1` enum)
- **Zero-caller methods and types:**
  - `EcnCodepoint::from_bits` and `EcnCodepoint::is_ce` (`rs/kuic/src/shared.rs`)
  - `ConnectionId::from_buf` (`rs/kuic/src/shared.rs`)
  - `RandomConnectionIdGenerator::set_lifetime` (`rs/kuic/src/cid_generator.rs`; keep `set_shard` and `set_generations`)
  - `Streams::remote_open_streams` (`rs/kuic/src/connection/streams/mod.rs`; also check whether `Streams::send_streams` can be dropped or kept for `moq-tokio/src/quic/driver/tests.rs:1888`)
  - `Datagrams::send_buffer_space` (`rs/kuic/src/connection/datagrams.rs`): gate behind `#[cfg(any(test, feature = "fuzz"))]` (matching `BenchSentPackets`) so `rs/kuic/benches/wire.rs` and `rs/kuic/benches/common/mod.rs` keep their empty-queue drain baseline, while removing it from the default public API and deleting the unused forwarding methods in `moq-tokio` (`quic::driver::Connection::datagram_send_buffer_space`, `quic::web::Session::datagram_send_buffer_space`)
- **Unused quinn-inherited config knobs:**
  - `server::Config::{validation_token, incoming_buffer_size}` and `pub mod validation_token` (`rs/kuic/src/config/server/`)
  - `transport::Config::{ack_frequency, initial_mtu, initial_rtt}` and `pub mod ack_frequency` (`rs/kuic/src/config/transport/`); update the two unit tests in `rs/moq-tokio/src/quic/driver/tests.rs` that set `initial_rtt` (use simulated clock advancement instead of mutating `initial_rtt`)
  - Replace `pub mtu: Option<mtu::Config>` on `transport::Config` with `pub mtu_discovery: bool` (default `true`), making `transport::mtu` `pub(crate)`. Update `rs/moq-tokio/src/quic/backend.rs` and `rs/moq-uring/src/quic/driver/mod.rs` from `transport.mtu = None` to `transport.mtu_discovery = false`, and remove the unreachable `ConfigError::Mtu` variant if `initial_mtu`/`min_mtu`/`mtu::Config` are all crate-private (check whether any public field still validates into `ConfigError::Mtu`).

Keep public (verified MoQ callers): `Endpoint::retry`, `RetryError`, and `Incoming::may_retry` (the QUIC Interop Runner through `moq-tokio`), `Endpoint::accept` (`moq-uring`), `start_accept`/`Accepting`/`Accepted`/`finish_accept` (`moq-tokio`), `ConnectionIdGenerator` + `InvalidCid` (`moq-tokio`'s `ServerIdGenerator`), `transport::Config::{limits, idle_timeout, handshake_timeout, receive_timestamps, congestion, datagram, segmentation_offload, qlog}`, `server::Config::{transport, migration, preferred_address_v4, preferred_address_v6, max_incoming}`, `endpoint::Config::{server, provider, reset_secret, cid_generator, max_udp_payload_size, grease_quic_bit, rng_seed}`, and `kuic::connection::mux` (`qmux`).

Re-grep the workspace and any downstream pins before hiding each item, in case a new caller landed since 2026-12-02. Run `just ci`.

Public API: breaking in unpublished `kuic 0.1.0` (listed above). Wire: none.

## Waiting

- moq-dev/moq: The macOS `just ci` gate stops at the RTMP receive-buffer assertion. The same test fails on `main`. Resume when the test passes on `main`, then rerun `just ci` before pushing. [Tracked macOS failures](https://github.com/moq-dev/moq/issues/10146).

## Related

- [Finalize kuic 0.1 public API for MoQ](/quest/m2/kuic-api/README.md) - parent epic
