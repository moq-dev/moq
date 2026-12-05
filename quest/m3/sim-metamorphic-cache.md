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
  - Generate random action scripts covering publish/group/frame creation, bounded `FETCH`, explicit range subscriptions, live-tail subscriptions with varied priority/order/max-age/ranges, live range updates, `SUBSCRIBE_DROP`/`SKIP`/`OLD`, `track::finish`, and publisher/subscriber aborts.
  - **Exact-equivalence oracle (stable, non-deadline, sufficient-capacity requests)**: on uninterrupted runs (no relay kills/restarts, no mid-read aborts, requests without subscriber `Max Age` or live-edge expiry deadlines, i.e., bounded `FETCH` and explicit range subscriptions that settle before end-of-script) where the requested history remains available at the publisher throughout both reads (no finite `Publisher Max Age` expiry per `drafts/draft-lcurley-moq-lite.md`) and both runs have enough cache/pool capacity to serve the requested range without capacity-pressure drops, run the exact same script and relay topology (`publisher -> 1..3 relays -> subscriber`) twice varying **only** relay cache state (warm pre-populated cache vs cold/disabled cache, plus evictions outside the active capacity bound). Wait for both runs to settle, then assert exact observational equivalence: identical completed group and frame sets, identical payload bytes per identity, strict frame order within each group (allowing lawful out-of-order group arrival across separate group streams per `drafts/draft-lcurley-moq-lite.md`), and identical terminal state. On this same uninterrupted non-deadline sufficient-capacity class, also compare direct `publisher -> subscriber` against `publisher -> 1..3 relays -> subscriber` to verify relaying itself adds no semantic divergence.
  - **Lawful-timing and pressure oracle (live-tail, subscriber or `Publisher Max Age`, cache-pressure, congestion, and faulted runs)**: because `AGENTS.md` permits a cache to make delivery faster (so a warm relay may answer a live `SUBSCRIBE` at group `G` while a cold relay catches `G+1` after an upstream RTT, finish a group before subscriber `Max Age` or finite `Publisher Max Age` expires while a cold fetch lawfully receives `SUBSCRIBE_DROP`, or finish a read before a scheduled restart) and tight cache caps under live traffic may lawfully drop historical groups under capacity pressure, do not assert exact set equality across warm and cold runs here. Instead: (a) validate each run **from its own resolved subscription start** (including runs that deliver zero groups) against all protocol delivery, in-group frame ordering, expiry, capacity-drop, and `SUBSCRIBE_DROP`/`SKIP`/`OLD` obligations (catching invalid verdicts such as `SUBSCRIBE_OLD` without a finite `Max Age` or an unaccounted end-of-subscription drop on the final unexpired group), (b) verify every group, frame, or gap proof served from cache is one upstream actually published and would lawfully serve (never fabricated or stale past provenance/bounds), (c) across shared identities delivered by both runs, assert identical payload bytes (`broadcast+track+group+frame`), and (d) verify relay-restart and outage recovery independently under dedicated failover invariants and [cluster-fault-schedules](/quest/m3/cluster-fault-schedules.md).
  - Print a single replayable seed command on failure (relying on [kio-sim-exact-replay](/quest/m3/kio-sim-exact-replay.md) so equal-deadline hash order and Tokio `select!` branches reproduce identically) and shrink via `proptest` to a minimal action sequence.
- Run a fast deterministic seed corpus in `just ci` and hook the wider randomized seed sweep into Nightly (checking `sim_sometimes!` coverage at sweep end).

Public API: additive test/sim-only macros in `kio` (behind `test` or `sim` feature); no production API change. Wire: none. (With [kio-sim-exact-replay](/quest/m3/kio-sim-exact-replay.md) required below, prerequisite clamping sorts this quest alongside `kio-sim-exact-replay` at the `0.22.0` cut.)

## Required

- [Exact deterministic replay for kio::clock::sim](/quest/m3/kio-sim-exact-replay.md) - ensures reported failing seeds reproduce equal-deadline ordering and Tokio `select!` branches identically before gating `just ci` on cache seeds

## Related

- [Adversarial deterministic simulation sweeps](/quest/m3/sim-adversarial-sweep.md) - shares Nightly sim sweep infrastructure and `sim_sometimes!` coverage checks
- [Cluster fault schedules](/quest/m3/cluster-fault-schedules.md) - multi-relay failover and partition schedules that benefit from `sim_sometimes!`
- [Formal invariants](/quest/m3/formal-invariants/README.md) - exhaustive bounded proofs complementing randomized metamorphic simulation
