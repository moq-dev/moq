# [L] Metamorphic cache-transparency oracle and recovery branch reachability

## Goal

Prove by differential randomized simulation that `moq-net`'s relay caching obeys the `AGENTS.md` cache rule: a warm relay never serves a group past `max_age` from its arrival at the relay, never invents content, skips, or ends, and otherwise answers as a cold relay does. The arrival deadline covers only groups the relay cannot judge otherwise: a finished group with no live feed past it, no known successor, and no timed `GROUP_END`. A live feed, successor, or timed end judges `max_age` against the publisher's edge instead, so a live-fed relay may serve its current group from cache however long it has held it. Instrument key `moq-net`/`moq-relay`/`kuic` recovery branches using [sim-assertions](/quest/0.22.0/sim-assertions.md)' `sim_sometimes!` macros so sweeps fail if a declared edge case or recovery path stops firing.

Non-goals: replacing exhaustive `kla` state-machine proofs ([formal-invariants](/quest/0.22.0/formal-invariants/README.md)), altering production wire behavior, adding persistent `.patch` mutation files for the sim oracle, or running `sim_sometimes!` overhead in release builds.

## Plan

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works):

- ✅ Add both `kio::clock::sim` reachability/assertion macros (`sim_always!`, `sim_sometimes!`, `sim_reachable!`) and a seeded `proptest` + `kio::clock::sim` metamorphic cache-transparency oracle in `m3` (rejected: relying solely on existing unit tests and TLA+ models; skipping reachability assertions so silent non-coverage goes undetected).
- ✅ Restated 2026-12-07 (maintainer, on https://github.com/moq-dev/moq/pull/11077, once the relay cache trusts the publisher's `max_age`): the oracle checks that a warm relay never serves past `max_age` from arrival at the relay, never invents content, skips, or ends, and otherwise answers as a cold relay does, with the arrival deadline scoped as the Goal says (rejected: exact warm/cold equivalence for every read, which arrival-based `max_age` trust breaks by design while a held group is fresh).
- ✅ Keep a fast fixed seed set in `just ci` and run wide randomized sweeps in Nightly alongside [sim-adversarial-sweep](/quest/0.22.0/sim-adversarial-sweep.md), so PRs catch deterministic regressions quickly without slowing `just ci` (rejected: Nightly-only with no PR gate; heavy sweeps inside `just ci`).

Decided 2026-12-12 (maintainer, `/quest-plan` on prioritizing verification):

- ✅ Split the `kio::clock::sim` assertion/reachability macros into [sim-assertions](/quest/0.22.0/sim-assertions.md) and gate this quest on [sim-assertions](/quest/0.22.0/sim-assertions.md) and [sim-adversarial-sweep](/quest/0.22.0/sim-adversarial-sweep.md) (clearing live sim-scheduler findings first) (rejected: keeping macros bundled here; starting the cache oracle ahead of `sim-adversarial-sweep`).
- ✅ Tiered broken-variant sensitivity: verify the oracle catches a scratch broken cache variant before trusting it, then rely continuously on `sim_sometimes!` reachability rather than maintaining persistent `.patch` mutations for the sim oracle (rejected: persistent `.patch` mutations for every sim oracle).

Implementation steps:

- Instrument key existing `moq-net` / `moq-relay` / `kuic` simulation recovery branches (backfill from cache vs upstream fetch, route switch mid-group, eviction under pressure, `SUBSCRIBE_SKIP`/`SUBSCRIBE_OLD`/`SUBSCRIBE_DROP`, `GOAWAY` drain handover) with `sim_sometimes!` from [sim-assertions](/quest/0.22.0/sim-assertions.md) so the sweep proves those paths are actually exercised.
- Build a metamorphic differential test harness in `rs/moq-net` (and/or `rs/moq-relay`) using `proptest` + `kio::clock::sim`:
  - Generate random action scripts covering publish/group/frame creation, bounded `FETCH`, explicit range subscriptions, live-tail subscriptions with varied priority/order/max-age/ranges, live range updates, `SUBSCRIBE_DROP`/`SKIP`/`OLD`, `track::finish`, and publisher/subscriber aborts.
  - **Exact-equivalence oracle (stable, non-deadline, sufficient-capacity requests)**: on uninterrupted runs (no relay kills/restarts, no mid-read aborts, requests without subscriber `Max Age` or live-edge expiry deadlines, i.e., bounded `FETCH` and explicit range subscriptions that settle before end-of-script) where the requested history remains available at the publisher throughout both reads (no finite `Publisher Max Age` expiry per `drafts/draft-lcurley-moq-lite.md`) and both runs have enough cache/pool capacity to serve the requested range without capacity-pressure drops, run the exact same script and relay topology (`publisher -> 1..3 relays -> subscriber`) twice varying **only** relay cache state (warm pre-populated cache vs cold/disabled cache, plus evictions outside the active capacity bound). Wait for both runs to settle, then assert exact observational equivalence: identical completed group and frame sets, identical payload bytes per identity, strict frame order within each group (allowing lawful out-of-order group arrival across separate group streams per `drafts/draft-lcurley-moq-lite.md`), and identical terminal state. On this same uninterrupted non-deadline sufficient-capacity class, also compare direct `publisher -> subscriber` against `publisher -> 1..3 relays -> subscriber` to verify relaying itself adds no semantic divergence.
  - **Lawful-timing and pressure oracle (live-tail, subscriber or `Publisher Max Age`, cache-pressure, congestion, and faulted runs)**: because `AGENTS.md` permits a cache to make delivery faster (so a warm relay may answer a live `SUBSCRIBE` at group `G` while a cold relay catches `G+1` after an upstream RTT, finish a group before subscriber `Max Age` or finite `Publisher Max Age` expires while a cold fetch lawfully receives `SUBSCRIBE_DROP`, or finish a read before a scheduled restart) and tight cache caps under live traffic may lawfully drop historical groups under capacity pressure, do not assert exact set equality across warm and cold runs here. Instead: (a) validate each run **from its own resolved subscription start** (including runs that deliver zero groups) against all protocol delivery, in-group frame ordering, expiry, capacity-drop, and `SUBSCRIBE_DROP`/`SKIP`/`OLD` obligations (catching invalid verdicts such as `SUBSCRIBE_OLD` without a finite `Max Age` or an unaccounted end-of-subscription drop on the final unexpired group), (b) verify every group, frame, or gap proof served from cache is one upstream actually published, served no later than `max_age` after it arrived at that relay unless a live feed, successor, or timed end judges it, and never an invented skip or end; past that window a warm relay answers as the cold one does, (c) across shared identities delivered by both runs, assert identical payload bytes (`broadcast+track+group+frame`), and (d) verify relay-restart and outage recovery independently under dedicated failover invariants and [cluster-fault-schedules](/quest/0.22.0/cluster-fault-schedules.md).
  - Print a single replayable seed command on failure (running each case through `kio::clock::sim::Replay`, so equal-deadline hash order and Tokio `select!` branches reproduce identically) and shrink via `proptest` to a minimal action sequence.
  - Prove the oracle has teeth by running it once against a scratch broken cache variant (e.g. serving past arrival `max_age` or inventing a skip) and confirming the oracle fails before dropping the scratch edit.
- Run a fast deterministic seed corpus in `just ci` and hook the wider randomized seed sweep into Nightly (checking `sim_sometimes!` coverage at sweep end).

Public API: none. Wire: none.

## Required

- [Add sim_always! and sim_sometimes! assertions with Replay aggregation to kio](/quest/0.22.0/sim-assertions.md) - provides the reachability macros and cross-process `Replay` aggregation used here
- [moq's sim suites run under adversarial schedules](/quest/0.22.0/sim-adversarial-sweep.md) - clears live `KIO_SIM_PROBE=1` and `KIO_SIM_SCHEDULE=random` failures and establishes the shared Nightly sim sweep

## Related

- [Cluster fault schedules](/quest/0.22.0/cluster-fault-schedules.md) - multi-relay failover and partition schedules that benefit from `sim_sometimes!`
- [Formal invariants](/quest/0.22.0/formal-invariants/README.md) - exhaustive bounded proofs complementing randomized metamorphic simulation
