# Non-browser benchmark coverage

## Goal

Every major unbenchmarked non-browser scaling surface in `moq` (a shared
seeded network-simulation benchmark harness, protocol gateways including
simulated-UDP `moq-srt` and `moq-webrtc`, HLS export, archive replay,
high-stream-count sessions, ephemeral hidden-prefix churn, simulated-QUIC
slow-viewer isolation and multi-relay failover, relay HTTP/ops endpoints,
skewed-churn relay load, headless JS packages, and secondary Rust crates) has
repeatable benchmarks using `swole` (for Rust) and headless CSV runners (for
JS), with deterministic suites wired into Nightly and real-socket load
workloads available locally, so scaling cliffs are caught before reaching
production.

Non-goals: browser/Chromium benchmarks (`bench/browser/`), optimizations or
protocol/API changes (measurement only; discovered bottlenecks become separate
follow-ups), and duplicating existing benchmark quests.

Once the child quests land, this epic's own remaining work is verifying that
`bench/README.md` documents every new benchmark target/workload (including
`SIM_SEED` replay usage) and that each Nightly Rust bench leg in
`sh/gh/nightly.sh` and `.github/workflows/nightly.yml` stays comfortably under
its 1-hour paired budget (splitting out a dedicated Nightly leg such as
`rust-gateways` if any leg approaches the cap).

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`):

- ✅ Non-browser benchmarks only: exclude all browser/Playwright/Chromium
  workloads from this epic (rejected: narrowing only to Tier 1; dropping the
  effort).
- ✅ Wire deterministic Rust `swole` microbenches and headless JS CSV benches
  into Nightly (`sh/gh/nightly.sh`), adding a new Nightly leg when needed to
  stay under the 1-hour paired cap, while keeping real-socket `moq-bench` load
  workloads local-only (`just bench-relay`, `just bench-profile`) (rejected:
  local-only for everything; Nightly for real-socket load workloads).
- ✅ Place all new benchmark quests in `0.22.x` (patch-safe additive, no API
  or wire changes) rather than splitting secondary crates into `m4` (rejected:
  deferring secondary crates to `m4`; dropping secondary crates).
- ✅ Cover heterogeneous slow/fast viewers, churn, and multi-relay failover
  with both deterministic virtual-time simulated-QUIC `swole` benches (for
  Nightly regression detection under bufferbloat) and a skewed-churn
  `moq-bench` workload (for local CPU/lock/heap profiling of a real relay)
  (rejected: virtual-time sim only; real-socket `moq-bench` only).
- ✅ Every new Rust benchmark target uses `swole`'s `#[bench]` harness (never
  `#[ignore]` nextest tests) so paired comparisons, allocation counters, and
  `retained_bytes` work uniformly across the workspace.
- ✅ Build a shared seeded network-simulation benchmark harness on
  `kio::clock::sim` + `moq_tokio::quic::driver::sim::Network` + `swole::Counter`
  with fixed Nightly seeds and a `SIM_SEED` env override so any specific
  network seed can be benchmarked and replayed deterministically (rejected:
  ad-hoc fixed seeds per bench file with no shared harness or override).
- ✅ Abstract `moq-srt` and `moq-webrtc` UDP sockets behind internal /
  `test-support` simulated UDP adapters so both gateways also run on the same
  seeded `Network` under deterministic bufferbloat and jitter (rejected:
  keeping gateways loopback-only).

Conventions for every child quest:

- Sweep both independent axes on every fan-out benchmark (`AGENTS.md`).
- Verify complete payload/output correctness before measuring so skipped work
  cannot read as a speedup.
- Impair networks with bufferbloat (queuing until drop), never random loss.
- Keep setup, fixture generation, and teardown outside timed calls, and use
  `swole`'s `retained_bytes` where heap growth is a primary risk.

Public API: none. Wire: none.

## Related

- [Audience-scale simulated-QUIC event benchmark](/quest/m4/scale-sim/README.md) - complementary virtual-time audience-ceiling suite
- [Archive reads count their store round trips](/quest/m4/archive-store-bench.md) - complementary store round-trip count test
- [Restore the remaining retained-heap benches on swole](/quest/m4/bench-retained-counters.md) - existing retained-heap counter restorations
- [Separate catch-up join age and measure delta-frame latency in moq-bench](/quest/m4/bench-latency-accounting.md) - complementary `moq-bench` latency accounting
- [Session benches sweep transport and version](/quest/m5/bench-transport-sweep.md) - parked transport x version matrix
- [Add native stream and datagram unicast forwarding to kixel-net and moq-relay](/quest/m3/kixel-net/unicast.md) - owns 2-hop `kixel-net` unicast stream/datagram benchmarks
