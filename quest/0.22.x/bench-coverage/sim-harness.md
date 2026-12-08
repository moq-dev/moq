# [M] Build a shared seeded network-simulation swole benchmark harness

## Goal

A reusable `test-support` network-simulation benchmark harness runs QUIC and
raw UDP (`moq-srt`, `moq-webrtc`) topologies on virtual time
(`kio::clock::sim` + `moq_tokio::quic::driver::sim::Network`) inside `swole`
benchmarks, reporting standardized `swole::Counter` simulated-network outcomes
beside CPU, allocations, instruction counts, and `retained_bytes`, using fixed
seeds by default and honoring `SIM_SEED=<u64>` (or comma-separated seeds) to
replay and benchmark any specific network seed locally.

Non-goals: replacing real-socket benchmarks (`just bench-relay`,
`just bench-kuic`), removing per-viewer simulator overhead for audience-ceiling
runs (`/quest/m4/scale-sim/viewer-cost.md` owns that), or changing public
non-`test-support` APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ shared seeded sim-bench
harness with fixed Nightly seeds + `SIM_SEED` env override, supporting both
QUIC endpoints and raw simulated UDP sockets for `moq-srt` and `moq-webrtc`
(rejected: ad-hoc fixed seeds per bench file; QUIC-only without gateway UDP
support).

Implementation guidance:

- **Raw UDP mode on `moq_tokio::quic::driver::sim::Network`:** today
  `driver::sim::Network::send` validates every datagram against QUIC's
  `kuic::sim::Rules`. Add a raw/unvalidated socket bind or per-socket mode
  under `test-support` (preserving QUIC `Rules` validation for QUIC sockets)
  so non-QUIC UDP protocols (SRT, WebRTC ICE/DTLS/SRTP) share the same seeded
  `Network`, `Path`, `Bottleneck` queue, latency, jitter, and link cuts.
- **Seeded `swole` runner & `SIM_SEED` override:** provide a small shared
  harness (under `moq-tokio`'s `test-support` or a shared bench helper module)
  that:
  - runs a scenario inside `kio::clock::sim::run` with deterministic endpoint
    `rng_seed`s derived from the network seed so identical seeds produce
    identical packet schedules and deterministic `just rs instructions` counts;
  - defaults to a fixed curated seed in Nightly (keeping series names and
    paired diffs stable) and reads `SIM_SEED` locally so a developer can
    benchmark or bisect a specific network seed on demand;
  - supports `kuic`'s plaintext `fuzz` crypto option alongside real TLS when a
    scenario wants to isolate protocol/relay cost from cipher cost.
- **Standardized `swole::Counter` metrics:** expose reusable counters for
  simulated-network outcomes reported alongside `swole`'s wall/CPU/allocs:
  simulated p50 and p99 delivery latency (us), delivered/skipped/evicted
  groups, stall duration (ms), failover gap (ms), bottleneck queue drops, and
  wire bytes.
- Add unit tests verifying deterministic replay (same seed yields identical
  packet/counter outcomes; different seeds diverge under jitter/impairments)
  and raw-UDP coexistence with QUIC `Rules`.

Public API: none (behind `test-support` only). Wire: none.

## Related

- [A simulated viewer costs as little as its real session does](/quest/m4/scale-sim/viewer-cost.md) - optimizes simulator overhead for audience-scale runs on the same `driver::sim::Network` stack
