# [S] Move fresh_port and dialer integration tests onto the simulated network

## Goal

The `fresh_port` and `dialer` integration tests in `rs/moq-tokio/tests/integration/` run deterministically on `kio::clock::sim` with no host-clock dial timeouts (keeping only the Unix descriptor-exhaustion test and the non-dialing WebSocket-fallback `dialable` check on real sockets), so they never fail under load.

Non-goals: raising the dial timeout, adding retries, or changing production reconnect or socket-binding behavior.

## Plan

Follow the [epic's rules](/quest/0.22.0/test-flakes-7/README.md).

Context: `rs/moq-tokio/tests/integration/fresh_port.rs:13-25` sets `DIAL = 1s` and wraps real UDP socket operations in `socket_step`, which resumes host time (`kio::clock::host_time(); tokio::time::resume();`). Under heavy host load during `just ci`, `connect(&client, proxy.addr)` at `fresh_port.rs:227` can exceed 1 s of wall time and fail with `ConnectTimeout(1s)`. `rs/moq-tokio/tests/integration/dialer.rs:9` shares the exact same `peer`, `proxy`, `drop_flow`, `fail`, and `socket_step` fixture from `fresh_port.rs`.

- **Simulated network support**:
  - `rs/moq-tokio/src/quic/backend.rs:394-417,507-520,568-584` already supports `Socket::Sim(driver::sim::Host, u16)` with ephemeral port `0` (`Bind::ephemeral()` returns `true` for `port == 0`, and `Client::fresh_port()` binds a fresh simulated port via `host.bind(0)` before dropping the old endpoint), and `Dialer` carries `simulated: bool` (`backend.rs:344-345,358-360`).
  - `rs/moq-tokio/src/quic/driver/sim.rs:39-41,72-74` exposes `Network::from_udp(udp::Network)` so raw simulated `kuic::sim::udp::Socket`s run on the same `udp::Network` as simulated `Server` and `Client` endpoints (as in `rs/moq-tokio/tests/integration/sim.rs:502` and `rs/moq-tokio/tests/integration/sim_client.rs`).
- **Migration**:
  - Move the shared `peer`, `proxy`, `drop_flow`, `reconnected`, and `fail` fixture in `rs/moq-tokio/tests/integration/fresh_port.rs` onto `kio::clock::sim::run` + `kuic::sim::udp::Network` + `moq_tokio::quic::driver::sim::Network::from_udp`.
  - Confirm the simulated `udp::Socket` proxy can black-hole one source port and rebind an upstream flow (replacing `UdpSocket` + `socket_step` while preserving the exact assertions in `a_rebinding_wakes_the_monitor_without_a_redial`, `a_redirect_switches_the_monitors_observed_address`, `a_dropped_flow_recovers_without_moving_a_healthy_connection`, `a_dropped_session_keeps_its_port`, `a_fixed_bind_port_survives_consecutive_failed_dials`, and all tests in `rs/moq-tokio/tests/integration/dialer.rs`).
  - Note that `moq_tokio::client::Config` rejects setting `sim` alongside `dialer` (`rs/moq-tokio/src/client.rs:163-166`) because a `Dialer` obtained from a simulated `Server` is already simulated (`backend.rs:345,442`); verify `closing_the_listener_ends_quic_redials` (`dialer.rs:84-112`) and `a_dialer_refuses_a_bind` (`dialer.rs:133-143`) work cleanly with a simulated `Server::dialer()`.
  - Keep the post-close `client.dialable(&"https://localhost/")` WebSocket-fallback assertion from `closing_the_listener_ends_quic_redials` (`dialer.rs:108`) on real sockets (for example as a small separate test that closes a listener without any timed dial): on a simulated dialer, `Client::dialable` (`rs/moq-tokio/src/client.rs:494-497`) takes `Transports::Host { quic }`, which has no WebSocket arm and returns `Undialable { missing: Quic }` once QUIC closes.
  - Keep `a_failed_socket_allocation_keeps_the_old_port_available_for_redial` (`fresh_port.rs:297-350`) on real sockets inside its `RLIMIT_NOFILE` child process, since it specifically tests OS file-descriptor exhaustion.
- **Verification**:
  - Reproduce the original failure before migrating by injecting a >1 s delay into the real proxy (never by loading the host CPU) to observe `ConnectTimeout(1s)`.
  - After migrating to the simulator, verify `a_dropped_flow_recovers_without_moving_a_healthy_connection` fails when `Client::fresh_port()` is temporarily disabled, proving the simulated port-rotation test still guards the behavior.

Public API: none. Wire: none.

## Closes

- [#13304](https://github.com/moq-dev/moq/issues/13304)

## Related

- [Transport tests stop waiting on real time](/quest/0.24/strict-tests/tokio.md) - broader migration of remaining `moq-tokio` tests off host time
