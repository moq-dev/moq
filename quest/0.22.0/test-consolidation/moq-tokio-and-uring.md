# [L] Consolidate duplicated transport tests across rs/moq-tokio and rs/moq-uring

## Goal

Cut ~24k LoC (~58% of the 41.3k test LoC across `rs/moq-tokio` 30.5k and `rs/moq-uring` 10.8k) by replacing duplicated per-backend MoQ-session and mock-driver integration suites with one shared backend-agnostic transport contract harness parameterized over `(TokioQuic, TokioWebSocket, UringQuic)`.

Non-goals: weakening any `klaw` model (`rs/moq-tokio/src/connection/tests/invariants.rs` declared via `mod invariants;` at `connection.rs:2196`, `rs/moq-uring/src/park/invariants.rs`), Kani cmsg proofs (`rs/moq-uring/src/udp/proof.rs`, `rs/kuic-sock/src/udp/cmsg/proof.rs`), `quic-stress`, `multicast`, or backend-specific io_uring kernel tests.

## Plan

Decided 2026-12-24 (maintainer, `/quest-plan`): ✅ consolidate `rs/moq-tokio` and `rs/moq-uring` onto one parameterized transport contract suite without `cargo-mutants`.

Approach:

1. **Shared backend-agnostic transport contract suite** (~3k LoC):
   - Parameterize one contract test suite over `(TokioQuic, TokioWebSocket, UringQuic)` covering handshake, TLS/ALPN/cert reload, bidirectional & unidirectional streams, datagrams, flow-control backpressure/receive-credit, and graceful/abrupt close + endpoint shutdown.
2. **Prune duplicated per-crate suites** (~24k LoC cut):
   - `rs/moq-tokio/`: prune `src/quic/driver/tests.rs` (3,609L/81 tests), `tests/integration/broadcast.rs` (2,762L/39 tests), `src/connection.rs:2194-4416` (`mod tests`, 2,223L/42 tests; **keep `mod invariants;` at `:2196` and `src/connection/tests/invariants.rs` compiled and running**), `tests/integration/receive_credit.rs` (1,689L), `src/quic/web/session/test.rs` (1,579L), `src/websocket.rs` (1,534L), `src/server.rs:1900-3257` (`mod tests`, 1,358L), and `tests/integration/backend.rs` (1,305L), deleting MoQ-layer re-testing already covered in `moq-net` and `kuic`.
   - `rs/moq-uring/`: prune `tests/integration/web.rs` (2,080L/31 tests), `src/worker.rs:911-2101` (1,191L/38 tests), `tests/integration/endpoint.rs` (987L), and replace the 6 `std::thread::sleep` calls in `tests/integration/socket_queues.rs:598-905` while keeping unique io_uring kernel/SQE/local-addr tests.
   - Keep ignored recipes wired to `just rs uring`, `just rs quic-stress`, `just rs multicast`, and `just test js-peers`.
   - **30-day empirical `"good tests"` & security guardrails (KEEP)**: preserve `moq-tokio::integration::peer_identity::an_unauthenticated_dial_reports_no_server` (caught a Windows regression in Platform CI [50996236582](https://github.com/moq-dev/moq/actions/runs/50996236582)), `connection::tests::dialing_never_logs_the_credential` (`rs/moq-tokio/src/connection.rs:2767`, credential-redaction guard), and the proven integration tests in `relay_fill.rs`, `datagram_tracks.rs`, `migrate.rs`, `failover.rs`, and `track_stats.rs` (2-7 transcript bug sessions each).
3. **Validation**: run `just ci` and `just rs uring` (where kernel supports io_uring), reporting before/after test LoC, test count, runtime, and coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Transport tests stop waiting on real time](/quest/0.24/strict-tests/tokio.md) - complementary host-clock cleanup
- [io_uring tests run on the manual clock](/quest/0.24/strict-tests/uring.md) - complementary host-clock cleanup
