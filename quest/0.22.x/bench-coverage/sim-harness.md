# [M] Build a shared seeded network-simulation swole benchmark harness

## Goal

A reusable `test-support` network-simulation benchmark harness runs QUIC and
protocol-agnostic UDP (`moq-srt`, `moq-webrtc`) topologies on virtual time
(`kio::clock::sim::run_seeded`) inside `swole` benchmarks, reporting
standardized `swole::Counter` simulated-network outcomes beside CPU,
allocations, and `retained_bytes`, using fixed curated seeds by default and
honoring `kio`'s existing `KIO_SIM_SEED` env var to replay and benchmark any
specific network seed locally.

Non-goals: replacing real-socket benchmarks (`just bench-relay`,
`just bench-kuic`), removing per-viewer simulator overhead for audience-ceiling
runs (`/quest/m4/scale-sim/viewer-cost.md` owns that), or changing public
non-`test-support` APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ shared seeded sim-bench
harness with fixed Nightly seeds + `KIO_SIM_SEED` override, supporting both
QUIC endpoints and raw simulated UDP sockets for `moq-srt` and `moq-webrtc`
(rejected: adding a second `SIM_SEED` env var; ad-hoc fixed seeds per bench
file; QUIC-only without gateway UDP support).

Implementation guidance:

- **Protocol-agnostic seeded UDP network layer:** extract the datagram routing
  and `Path`/`Link`/`Bottleneck` impairment engine out of
  `moq_tokio::quic::driver::sim::Network` into a protocol-agnostic `test-support`
  layer (for example in `kuic::sim` or a shared sim module) that does not pull
  in `moq-tokio` or enforce QUIC `Rules`. Keep `moq_tokio::quic::driver::sim::Network`
  as a thin wrapper enforcing `kuic::sim::Rules` on QUIC endpoints, while
  `moq-srt` (which has no `moq-tokio` dependency) and `moq-webrtc` bind raw
  simulated UDP sockets directly on the shared seeded network.
- **Seeded `swole` runner using `kio::clock::sim::run_seeded` and
  `KIO_SIM_SEED`:** provide a small shared bench helper that:
  - selects a fixed curated seed by default (so Nightly runs are never left on
    `kio`'s random fallback when `KIO_SIM_SEED` is unset), and overrides it
    when `KIO_SIM_SEED=<u64>` is set locally;
  - passes that seed directly into `kio::clock::sim::run_seeded(seed, ...)`
    and derives `Network::new` and endpoint `rng_seed` values from the same
    seed so the simulator scheduler, network impairments, and endpoints all
    replay from one seed;
  - supports `kuic`'s plaintext `fuzz` crypto option alongside real TLS when a
    scenario isolates protocol/relay cost from cipher cost.
- **Standardized `swole::Counter` metrics:** expose reusable counters for
  simulated-network outcomes reported alongside `swole`'s wall/CPU/allocs:
  simulated p50 and p99 delivery latency (us), delivered/skipped/evicted
  groups, stall duration (ms), failover gap (ms), bottleneck queue drops, and
  wire bytes.
- **Determinism boundary & tests:** per `rs/kio/src/clock/sim.rs`, a seed
  replays simulator time, task wake order, and network impairments, not
  in-process std `HashMap` seeds or `tokio::select!` branch randomization. Add
  unit tests verifying exact network-layer replay (or full replay via
  `kio::clock::sim::Replay` across fresh processes) for identical seeds,
  divergence under distinct seeds with jitter/impairments, and raw-UDP
  coexistence with QUIC `Rules`.

Public API: none (behind `test-support` only). Wire: none.

Keep git-sourced `swole` in dev-dependencies. Report network totals even
on clean paths, and record percentiles once per complete benchmark call
because `swole::Counter` adds values. On failure print the selected
`KIO_SIM_SEED` for replay. Exercise raw packets starting with `0x80` on the
same network as QUIC so a global QUIC observer would fail the test.

## Waiting

- Maintainer: Should this harness support plaintext QUIC directly? The driver can connect without reading ALPN, but the relay requires ALPN and kuic plaintext supplies no handshake data.
  - Keep plaintext for direct driver benchmarks and TLS for relay scenarios (Recommended) - isolates cipher cost without changing relay negotiation. The viewer-cost quest already covers relay null crypto.
  - Defer all plaintext support to the viewer-cost quest - reduces this harness to TLS and raw UDP, dropping the planned direct plaintext option.
  - Include plaintext relay sessions here - requires implementing simulated handshake metadata and integrating it with the relay backend.

## Related

- [A simulated viewer costs as little as its real session does](/quest/m4/scale-sim/viewer-cost.md) - optimizes simulator overhead for audience-scale runs on the same simulated network stack
