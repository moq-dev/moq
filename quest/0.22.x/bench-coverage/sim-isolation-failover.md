# [M] Benchmark slow-viewer isolation, multi-relay failover, mixed priority, and join storms on simulated QUIC

## Goal

`rs/moq-relay/benches/relay_sim.rs` runs deterministic, seeded virtual-time
QUIC relay scenarios on `swole` covering bufferbloated slow-vs-fast viewer
isolation, 2-hop cluster failover and `GOAWAY` drain, mixed-priority video +
control/telemetry under bufferbloat and outages, and swept join/ramp bursts,
reporting both compute/memory (`retained_bytes`, allocations, instructions)
and simulated-network `swole::Counter` outcomes, wired into Nightly
(`sh/gh/nightly.sh`).

Non-goals: optimizing relay code, changing wire protocols, or duplicating the
audience-ceiling event scenario in `/quest/m4/scale-sim/event.md`.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ deterministic seeded
simulated-QUIC `swole` benches wired into Nightly (using the shared sim
harness with `kio::clock::sim::run_seeded` and `KIO_SIM_SEED` override),
alongside a separate real-socket churn workload for local profiling.

Implement `rs/moq-relay/benches/relay_sim.rs` (workspace-unique name) on
`swole::bench` using the shared seeded harness (`driver::sim::Network` +
`kio::clock::sim::run_seeded`):

- **Slow-vs-fast viewer isolation (`slow_viewer_isolation`):** one publisher
  writing video+audio through a real `moq-relay` to fast viewers and
  bufferbloated slow viewers (queuing bottleneck until drop, never random
  loss). Sweep total viewers (8, 32, 64) x slow share (0%, 25%, 50%). Assert
  fast viewers deliver complete streams without spurious eviction and record
  fast-viewer p99 latency, slow-viewer skipped/evicted groups, and relay
  `retained_bytes`.
- **2-hop cluster failover & `GOAWAY` drain (`cluster_failover`):** edge ->
  core -> edge cluster with an alternate core path. Sweep active subscriptions
  (10, 100, 500) x cut mode (abrupt upstream link cut vs graceful `GOAWAY`
  drain). Report failover gap ms, duplicate/retransmit bytes, and verify
  resumed stream continuity.
- **Mixed-priority media + control/telemetry (`mixed_priority`):** bulk video
  competing with high-priority small control groups and datagrams over a
  bufferbloated link with a scheduled outage window. Sweep link headroom
  (tight vs moderate congestion) x control rate (20, 100 Hz), reporting
  control p99 latency, stall ms, and video skip counts.
- **Join burst / ramp loss (`join_ramp`):** sweep broadcast count (10, 50,
  100) x subscriptions per connection (4, 20, 40) independently (keeping 50 x
  20 as one row) ramping simultaneously across a relay, reporting ramp-phase
  group loss separately from steady-state group loss (zero steady-state loss
  required).
- Register `[[bench]] name = "relay_sim"` in `rs/moq-relay/Cargo.toml` (with
  `required-features = ["test-support"]`) and wire into `sh/gh/nightly.sh`
  (and `sh/rs/instructions.sh` if single-threaded instruction counting is
  clean and within budget).

Public API: none. Wire: none.

## Required

- [Build a shared seeded network-simulation swole benchmark harness](/quest/0.22.x/bench-coverage/sim-harness.md) - provides the seeded network, `KIO_SIM_SEED` runner, and `swole::Counter` plumbing

## Related

- [A nightly simulated event runs a relay cluster at audience scale](/quest/m4/scale-sim/event.md) - audience-ceiling event scenario on the same simulated-QUIC stack
- [Separate catch-up join age and measure delta-frame latency in moq-bench](/quest/m4/bench-latency-accounting.md) - real-socket `moq-bench` counterpart for ramp vs live latency
