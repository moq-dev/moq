# [L] Prove moq-net reconnect and warm-pull invariants with kio::model and retire Handover and WarmSettle TLA+ specs

## Goal

`moq-net`'s client reconnect/GOAWAY handover policy (`rs/moq-net/src/reconnect.rs`, `rs/moq-tokio/src/connection.rs`) and warm-pull routing selection (`rs/moq-net/src/route/`) are checked directly via `kio::model` (including fairness-based settling and eventual-delivery liveness), every unverified implicit invariant across reconnect, route state machines around `route-algebra`, and warm pulls is extracted and proved or refuted with a counterexample fix/quest, and `rs/moq-net/verify/{reconnect,warm}/` (`Handover.tla`, `WarmSettle.tla`) plus `.agents/skills/verify-{reconnect,warm}/` are deleted.

Boundaries and non-goals: keep the Agda unbounded convergence proof in `rs/moq-net/verify/route-algebra/` intact; Rust proofs only (no hand-written `js/net` formalization until [rs2ts-js](/quest/m5/rs2ts-js.md)); coordinate with [connect-policy-state](/quest/m4/connect-policy-state.md) and [cache-routing/select](/quest/m3/cache-routing/select.md).

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Replace `Handover.tla` and `WarmSettle.tla` with pure `kio::model` state machines (using `kio::model`'s SCC liveness checker), delete `reconnect-trace-validation.md`, and retire both `.tla` specs and their `verify-*` skills (rejected: keeping TLA+ for liveness models like `WarmSettle.tla`; keeping trace validation).
- ✅ Keep `rs/moq-net/verify/route-algebra/` (Agda) for unbounded network convergence proofs.
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Scope:
1. **Reconnect and GOAWAY handover (`Handover.tla` replacement):** Check `moq_net::Reconnect` (and its `moq_tokio::Connection` lifecycle boundary) directly with `kio::model`, covering per-dial tokens (`Dials`), predecessor drain/retirement, fallback probes, redirect redials, and restart handoffs. Preserve negative witness tests for any open findings until fixed.
2. **Warm-pull settling (`WarmSettle.tla` replacement):** Check the ranked-reader warm-pull selection rule with `kio::model` liveness (`PullsQuiet` / `EventuallyFed` over bounded topologies including the `Drones`, `Flap`, and `Mesh503` graphs), plus negative witnesses matching the rejected `Pick` and `Orderless` rules so the liveness check has teeth.
3. **Implicit routing/reconnect invariants outside `route-algebra`:** Extract and prove implicit invariants in `route::node` / `route::relay` state machines around the Agda-proved rank/extend/refuse core (claim lifecycle, loop freedom during transitions, stale-session demotion, two sessions to one neighbour, saturated claim costs).
4. Delete `rs/moq-net/verify/{reconnect,warm}/` and `.agents/skills/verify-{reconnect,warm}/` once `kio::model` matches or exceeds their coverage.

Public API: none. Wire: none.

## Required

- [Add fairness-based liveness and SCC checking to kio::model](/quest/m4/formal-invariants/kio-model-liveness.md) - checks `PullsQuiet`, `EventuallyFed`, and handover progress without TLC

## Related

- [The connect policy's state lives in one place, in both languages](/quest/m4/connect-policy-state.md) - unifies the reconnect lifecycle checked here
- [Relays pull each broadcast from a warm copy, ranked by reader](/quest/m3/cache-routing/select.md) - ports the ranked-reader warm-pull rule
- [A route's forwarding and advertising decide reachability in one place](/quest/m4/route-forward-states.md) - unifies route reachability and waiting reasons
