# [L] Transport tests stop waiting on real time

## Goal

Every `rs/moq-tokio`, `rs/qmux` and `rs/moq-shaper` test passes under strict `vango test`. On 2026-12-22, 89 of `moq-tokio`'s 639 tests failed on Linux, and three in the other two.

## Plan

Follow the [epic's rules](/quest/0.24/strict-tests/README.md).

- **`moq-tokio` integration** (`tests/integration/`, 54 failures): `broadcast` (19), `backend` (8), `tokens` (6), `reconnect` (5), `close_code` and `migrate` (3 each), then one or two in seven more. Run the real endpoints on a `Manual` clock and await the session or track event. Advance it through backoff in `reconnect`, and await the verdict or revocation in `tokens`. Move `migrate`, `congestion` and `receive_credit` onto the simulator in `sim.rs` where path timing matters.
- **`moq-tokio` library** (35 failures): `connection::tests` (10), `quic::web::session::test` (9), `quic::driver::tests` (7), then websocket, client and server tests. Same fix. The driver tests can use `quic::driver::sim` directly.
- **Own process**: `provider.rs`'s `the_installed_provider_runs_every_primitive`, `tcp::tests::tls_runs_on_a_provider_without_quic` and `mdns::tests::a_stolen_proof_does_not_transfer` install a process-wide provider or need a fresh one. Pass the provider to the endpoint. Where the process default is what the test covers, use the helper from [the isolation quest](/quest/0.24/strict-tests/isolation.md), or add it here if this lands first.
- **Files**: `src/server.rs` and `src/server/test.rs` put sockets and certificates in `/tmp`.
- **`qmux`**: `pacing::test::tcp_publisher_stalls…` waits out real pacing, so pace on the clock.
- **`moq-shaper`**: `tests/integration/cli.rs` waits for a 100 ms report interval and `tests/integration/webrtc.rs` runs a session through real delays. Drive the shaper in process on a `Manual` clock, with the loop that prints a line each `--report-interval`, and leave the CLI test the report it writes on exit.
- **macOS**: `src/mdns.rs` has more failures there.

Public API: none. Wire: none.
