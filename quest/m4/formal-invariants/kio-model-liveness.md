# [M] Add fairness-based liveness and SCC checking to kio::model

## Goal

`rs/kio/src/model.rs` supports checking temporal liveness properties (eventually-holds `<>P`, settles `<>[]P`, and response `[](P => <>Q)` / no-livelock) under weak and strong action fairness over a `Machine`/`Explore` state graph via strongly connected component (SCC) analysis, returning a minimal lasso counterexample (stem plus cycle) when violated. Existing safety, transition, and quiet-state checks stay fast in `cargo nextest`.

Boundaries and non-goals: keep `kio::model` free of MoQ concepts (per `rs/kio/AGENTS.md`); no general LTL parser unless needed (typed Rust predicate combinators over state and enabled/taken events suffice); no TLC dependency.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants): ✅ extend `kio::model` with liveness/SCC checking so Rust can replace all TLA+ models in `rs/moq-net/verify/` (including the liveness-dependent specs `WarmSettle.tla`, `SendCredit.tla`, `ReceiveCredit.tla`, `ResumeReader.tla`, and `SubscribeDedup.tla`) rather than keeping TLC alive for liveness alone (rejected: keeping TLA+ for liveness models; keeping all TLA+ models).

Guidance:
- Today `rs/kio/src/model.rs` tracks 64-bit state fingerprints and parent pointers in BFS, which checks `invariant`, `transition`, and terminal `quiet` states.
- Add an optional liveness check mode that builds the compact transition graph (or edge list over state indices) alongside BFS, runs Tarjan's SCC algorithm, and iteratively prunes unfair subgraphs to find any fair cycle violating the property:
  - Weak fairness on an action/event class `A`: if `A` is enabled in every state of a candidate SCC and never taken on any edge inside that SCC, no cycle in that SCC can satisfy weak fairness on `A` (prune the SCC; any sub-SCC also has `A` enabled everywhere and untaken).
  - Strong fairness on `A`: if a candidate SCC has no internal edge taking `A`, do not discard the whole SCC if `A` is enabled in only a subset of its states (for example, state `x` has a self-loop where `A` is disabled while `y` enables `A` exiting the SCC). Instead, remove the states in the SCC where `A` is enabled and recompute SCCs on the remaining subgraph until a fixed point is reached, so every fair subcycle (such as the livelock at `x`) is checked.
  - Extract a concrete lasso trace (shortest BFS path from `init` into the violating fair SCC, plus a cycle inside that SCC that visits every required fairness edge while violating the liveness predicate).
- Keep the existing safety-only `check()` path allocation-light so pure safety checks pay no graph-edge memory overhead.
- Verify the liveness checker itself with unit tests covering: passing weak/strong fairness, failing livelock/flapping cycles (mirroring `WarmSettle`'s `Pick`/`Orderless` open findings), starvation under weak vs strong fairness, a strong-fairness subcycle where an SCC mixes states with `A` enabled and a self-looping state with `A` disabled, and lasso trace replay.

Public API: additive methods/types under `kio::model` (behind the existing `model` dev feature). Wire: none.

## Related

- [moq-net's send credit is a pure state machine checked in cargo test](/quest/m4/send-credit-machine.md) - uses `kio::model` for safety checks
