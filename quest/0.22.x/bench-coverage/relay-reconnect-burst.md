# [M] Benchmark relay reconnect bursts after a crash across fleet size and bufferbloat

## Goal

A deterministic, seeded simulated-time `swole` benchmark in `moq-relay` restarts a relay under 100 to 10,000 reconnecting clients swept independently over fleet size and access-link bufferbloat queue depth (queuing until drop, never random loss), reporting peak handshakes per 10 ms window and full-recovery time (time until every client serves again) as `swole::Counter` outcomes alongside compute/memory metrics, so changes to `Backoff` defaults or retry jitter (such as [#11579](https://github.com/moq-dev/moq/pull/11579)'s 50–200 ms first-redial jitter) show their herd cost as a reproducible number.

Non-goals: changing relay admission pacing or `Backoff` defaults in this PR (file a follow-up quest if 10,000-client recovery stalls past a second), using random packet loss, or adding real-socket load tests here.

## Plan

Taken from [#11965](https://github.com/moq-dev/moq/issues/11965) (found while reviewing [#11579](https://github.com/moq-dev/moq/pull/11579), which lowered default first-redial backoff after a healthy drop from 0.5–1 s to 50–200 ms in Rust `moq_net::reconnect::Backoff` and JS `Reload`, increasing theoretical post-crash burst density by ~3.3x).

Guidance:

1. **Scenario (`rs/moq-relay/benches/relay_sim.rs`, or `relay_reconnect_burst.rs` if `relay_sim.rs` has not landed yet)**:
   - Build on the shared seeded network-simulation `swole` harness from sim-harness (`kio::clock::sim::run_seeded` + `KIO_SIM_SEED` override + `moq_tokio::quic::driver::sim`, matching `rs/moq-tokio/tests/integration/sim_client.rs`). Prefer adding `reconnect_burst` as a scenario inside `rs/moq-relay/benches/relay_sim.rs` (when [sim-isolation-failover](/quest/0.22.x/bench-coverage/sim-isolation-failover.md) is already present) to avoid linking a second heavy `moq-relay` + `test-support` bench binary and duplicating `Cargo.toml` / `sh/gh/nightly.sh` plumbing.
   - Topology: one relay host and `N` reconnecting client hosts, each path impaired with a `Bottleneck` queue (bufferbloat, dropping only on queue overflow, never random loss).
   - Setup (outside the timed burst measurement): bring all `N` clients online and verify every client is serving before triggering the relay crash/restart.
   - Timed recovery window: abruptly restart the relay, drive simulated time until every client has reconnected and is serving again (verifying complete recovery so dropped/stalled clients cannot read as fast recovery), and record:
     - `detect_ms`: simulated time until clients detect the loss (under default QUIC settings, `rs/moq-tokio/src/quic.rs:305`'s 10 s idle timeout dominates because a restarted endpoint generates a fresh stateless reset key by default in `rs/kuic/src/config/endpoint.rs:29-40`; report detection separately from post-detection reconnect recovery, or exercise both shared-reset-key rapid detection and default idle-timeout detection).
     - `peak_handshakes_10ms`: maximum completed handshakes in any 10 ms simulated-time bucket.
     - `recovery_ms`: simulated time from loss detection until 100% of clients serve again (plus total time from restart).
     - Bottleneck queue drops and relay `retained_bytes`.
2. **Two-axis sweep (`AGENTS.md`)**:
   - Sweep both independent axes cleanly:
     - Fleet size: `100`, `1_000`, `10_000` clients (keeping runtime within Nightly's 1-hour paired budget; use `kuic`'s plaintext `fuzz` crypto option alongside a real-TLS anchor point if full TLS at 10,000 clients exceeds budget, documenting the trade-off).
     - Access-link bufferbloat queue depth: e.g. shallow vs deep bottleneck queue (varying queue depth/bandwidth headroom so queueing-delay vs tail-drop regimes are both exercised).
3. **Wiring & follow-up boundary**:
   - Register the target in `rs/moq-relay/Cargo.toml` (`harness = false`, `required-features = ["test-support"]`, reusing `relay_sim` if present), wire into `sh/gh/nightly.sh`, and document in `bench/README.md`.
   - Record measured numbers comparing baseline vs [#11579](https://github.com/moq-dev/moq/pull/11579) defaults in the PR. If post-detection recovery at 10,000 clients stalls past 1 s, file a separate follow-up quest for retry-jitter widening or server-side admission pacing rather than mixing protocol tuning into this benchmark PR.

Public API: none. Wire: none.

## Closes

- [#11965](https://github.com/moq-dev/moq/issues/11965)

## Related

- [Benchmark slow-viewer isolation, multi-relay failover, mixed priority, and join storms on simulated QUIC](/quest/0.22.x/bench-coverage/sim-isolation-failover.md) - sibling simulated-QUIC relay benchmark suite (`relay_sim.rs`)
- [QUIC startup defaults and reconnect recovery tuning](/quest/0.22.x/quic-startup-reconnect-tuning.md) - PR [#11579](https://github.com/moq-dev/moq/pull/11579) that lowered default first-redial jitter to 50–200 ms
- [A nightly simulated event runs a relay cluster at audience scale](/quest/m4/scale-sim/event.md) - audience-scale simulated-QUIC event benchmark
