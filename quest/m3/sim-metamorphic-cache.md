# [L] Metamorphic cache-transparency oracle and sim_sometimes! reachability assertions

## Goal

Prove by differential randomized simulation that `moq-net`'s relay caching obeys the `AGENTS.md` cache-transparency rule: what a subscription delivers never depends on what a relay cache happens to hold. Pair that oracle with Antithesis-style `sim_always!`, `sim_sometimes!`, and `sim_reachable!` instrumentation in `kio::clock::sim` so deterministic simulation sweeps fail if a declared edge case or recovery path stops firing, catching silent test regressions where refactoring turns a fault-injection test into a no-op.

Non-goals: replacing exhaustive `kla` state-machine proofs ([formal-invariants](/quest/m3/formal-invariants/README.md)), altering production wire behavior, or running `sim_sometimes!` overhead in release builds.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works):

- ✅ Add both `kio::clock::sim` reachability/assertion macros (`sim_always!`, `sim_sometimes!`, `sim_reachable!`) and a seeded `proptest` + `kio::clock::sim` metamorphic cache-transparency oracle in `m3` (rejected: relying solely on existing unit tests and TLA+ models; skipping reachability assertions so silent non-coverage goes undetected).
- ✅ Keep a fast fixed seed set in `just ci` and run wide randomized sweeps in Nightly alongside [sim-adversarial-sweep](/quest/m3/sim-adversarial-sweep.md), so PRs catch deterministic regressions quickly without slowing `just ci` (rejected: Nightly-only with no PR gate; heavy sweeps inside `just ci`).

Implementation steps:

- Add lightweight, test/sim-gated assertion macros in `rs/kio` (`sim_always!`, `sim_sometimes!`, `sim_reachable!`, compiled out outside `cfg(test)` or the sim feature so release builds pay zero cost). Track per-site hit counts inside the active `kio::clock::sim` harness and provide a sweep-end check (`SimAssertions::verify()` or equivalent) that fails a multi-seed run if any `sim_always!` failed or any declared `sim_sometimes!` site recorded zero hits across the sweep.
- Instrument key existing `moq-net` / `moq-relay` / `kuic` simulation recovery branches (backfill from cache vs upstream fetch, route switch mid-group, eviction under pressure, `SUBSCRIBE_SKIP`/`SUBSCRIBE_OLD`/`SUBSCRIBE_DROP`, `GOAWAY` drain handover) with `sim_sometimes!` so the sweep proves those paths are actually exercised.
- Build a metamorphic differential test harness in `rs/moq-net` (and/or `rs/moq-relay`) using `proptest` + `kio::clock::sim`:
  - Generate random action scripts covering publish/group/frame creation, subscribe with varied priority/order/max-age/ranges, live range updates, `SUBSCRIBE_DROP`/`SKIP`/`OLD`, bounded `FETCH`, `track::finish`, and publisher/subscriber aborts.
  - **Cache-transparency oracle (primary)**: execute the exact same logical script, relay topology (`publisher -> 1..3 relays -> subscriber`), and network/fault schedule twice, varying **only** relay cache state (warm pre-populated cache, cold/disabled cache, randomized cache size caps and evictions). Hold relay restarts and link faults identical across both runs so outages never masquerade as cache-transparency failures. Assert observational equivalence of subscriber-visible outcomes (delivered group/frame identities and payloads, monotonic ordering per subscription contract, terminal state, and no fabricated gaps or stale data that upstream would not answer).
  - **Healthy direct-vs-relayed equivalence**: on fault-free (no relay kills/restarts) runs, also compare direct `publisher -> subscriber` against `publisher -> 1..3 relays -> subscriber` to verify relaying itself introduces no semantic divergence (keeping allowed live-edge skip under matched congestion accounted for without inventing arbitrary magic thresholds). Test relay-restart and failover behavior independently under dedicated failover invariants and [cluster-fault-schedules](/quest/m3/cluster-fault-schedules.md), never by asserting a killed relay produces the same terminal state as an un-interrupted direct connection.
  - Ensure any failing seed prints a single replayable seed command (aligning with [kio-sim-exact-replay](/quest/m3/kio-sim-exact-replay.md)) and shrinks via `proptest` to a minimal action sequence.
- Run a fast deterministic seed corpus in `just ci` and hook the wider randomized seed sweep into Nightly (checking `sim_sometimes!` coverage at sweep end).

Public API: additive test/sim-only macros in `kio` (behind `test` or `sim` feature); no production API change. Wire: none.

## Related

- [Exact deterministic replay for kio::clock::sim](/quest/m3/kio-sim-exact-replay.md) - guarantees failing seeds reproduce identically
- [Adversarial deterministic simulation sweeps](/quest/m3/sim-adversarial-sweep.md) - shares Nightly sim sweep infrastructure and `sim_sometimes!` coverage checks
- [Cluster fault schedules](/quest/m3/cluster-fault-schedules.md) - multi-relay failover and partition schedules that benefit from `sim_sometimes!`
- [Formal invariants](/quest/m3/formal-invariants/README.md) - exhaustive bounded proofs complementing randomized metamorphic simulation
