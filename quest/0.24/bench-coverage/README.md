# [M] Non-browser benchmark coverage

## Goal

Every major unbenchmarked non-browser scaling surface in `moq` (a shared
seeded network-simulation benchmark harness, protocol gateways including
simulated-UDP `moq-srt` and `moq-webrtc` running on `kio`'s simulator, HLS
export, archive replay, high-stream-count `moq-lite-07` sessions, ephemeral
hidden-prefix churn, simulated-QUIC slow-viewer isolation and multi-relay
failover, relay HTTP/ops endpoints, skewed-churn relay load, headless JS
packages, and secondary Rust crates) has repeatable benchmarks using `swole`
(for Rust) and headless CSV runners (for JS), with deterministic suites wired
into Nightly and real-socket load workloads available locally, so scaling
cliffs are caught before reaching production.

Non-goals: browser/Chromium benchmarks (`bench/browser/`), optimizations or
protocol/API changes (measurement only; discovered bottlenecks become separate
follow-ups), and duplicating existing benchmark quests.

Once the child quests land, this epic's own remaining work is verifying that
`bench/README.md` documents every new benchmark target/workload (including
`KIO_SIM_SEED` replay usage) and that each Nightly Rust bench leg in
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
- ✅ Place all new benchmark quests in `0.22.x` as an explicit exception to
  `quest/README.md`'s default `0.24` placement for benchmarks: the maintainer
  wants these non-browser scaling gaps closed during the active additive cycle
  ahead of `0.23` rather than waiting behind `0.23` (rejected: deferring
  benchmarks or secondary crates to `0.24`; dropping secondary crates).
- ✅ Cover heterogeneous slow/fast viewers, churn, and multi-relay failover
  with both deterministic virtual-time simulated-QUIC `swole` benches (for
  Nightly regression detection under bufferbloat) and a skewed-churn
  `moq-bench` workload (for local CPU/lock/heap profiling of a real relay)
  (rejected: virtual-time sim only; real-socket `moq-bench` only).
- ✅ Every new Rust benchmark target uses `swole`'s `#[bench]` harness (never
  `#[ignore]` nextest tests) with workspace-unique target names so paired
  comparisons, allocation counters, and `retained_bytes` work cleanly in
  unified Cargo/Nightly invocations.
- ✅ Build a shared seeded network-simulation benchmark harness on
  `kio::clock::sim::run_seeded` + `kuic::sim` / `moq_tokio::quic::driver::sim`
  + `swole::Counter`, using fixed seeds by default in Nightly and reading
  `kio`'s existing `KIO_SIM_SEED` env var locally so any specific network seed
  can be benchmarked and replayed without adding a second seed env var
  (rejected: a new `SIM_SEED` env var; ad-hoc fixed seeds per bench file).
- ✅ Scope `moq-srt` and `moq-webrtc` benchmark plumbing to run both their
  UDP sockets and their internal tasks on `kio`'s simulator (via internal /
  `test-support` socket and task-spawner adapters) so both gateways execute on
  the shared seeded network under deterministic bufferbloat and jitter
  (rejected: replacing only the UDP socket while leaving `tokio::spawn` in
  place; keeping gateways loopback-only).

Conventions for every child quest:

- Sweep both independent axes on every fan-out benchmark (`AGENTS.md`).
- Give every new `[[bench]]` target a workspace-unique name so Nightly legs
  and `bench/targets.py` never collide across crates.
- Verify complete payload/output correctness before measuring so skipped work
  cannot read as a speedup.
- Impair networks with bufferbloat (queuing until drop), never random loss.
- Keep setup, fixture generation, and teardown outside timed calls, and use
  `swole`'s `retained_bytes` where heap growth is a primary risk.

Public API: none. Wire: none.

## Related

- [Audience-scale simulated-QUIC event benchmark](/quest/0.24/scale-sim/README.md) - complementary virtual-time audience-ceiling suite
- [Archive reads count their store round trips](/quest/0.24/archive-store-bench.md) - complementary store round-trip count test
- [Restore the remaining retained-heap benches on swole](/quest/0.24/bench-retained-counters.md) - existing retained-heap counter restorations
- [Separate catch-up join age and measure delta-frame latency in moq-bench](/quest/0.24/bench-latency-accounting.md) - complementary `moq-bench` latency accounting
- [Session benches sweep transport and version](/quest/parked/bench-transport-sweep.md) - parked transport x version matrix
- [Add native Service::Stream unicast forwarding to kixel-net and opt-in moq-relay](/quest/0.22.x/kixel-net/unicast-stream.md) - owns 2-hop `kixel-net` unicast stream benchmarks
- [Add Service::Datagram unicast forwarding to kixel-net, @kixel/net, and moq-relay](/quest/0.23/kixel-net/unicast-datagram.md) - owns 2-hop `kixel-net` unicast datagram benchmarks
