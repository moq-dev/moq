# [L] Prove moq-net reconnect and routing invariants with kla and retire Handover TLA+

## Goal

`moq-net`'s client reconnect/GOAWAY handover policy (`rs/moq-net/src/reconnect.rs`, `rs/moq-tokio/src/connection.rs`) and existing routing state machines (`rs/moq-net/src/route/`) are checked directly via `kla` (including fairness-based settling and eventual-delivery liveness), every unverified implicit invariant across reconnect and route state machines around `route-algebra` is extracted and proved or refuted with a counterexample fix/quest, and `rs/moq-net/verify/reconnect/` (`Handover.tla`) plus `.agents/skills/verify-reconnect/` are deleted.

Boundaries and non-goals: keep the Agda unbounded convergence proof in `rs/moq-net/verify/route-algebra/` intact; Rust proofs only (no hand-written `js/net` formalization until [rs2ts-js](/quest/m5/rs2ts-js.md)); coordinate with [connect-policy-state](/quest/m4/connect-policy-state.md). Warm-pull liveness and retiring `rs/moq-net/verify/warm/` (`WarmSettle.tla`) plus `.agents/skills/verify-warm/` moved to [cache-routing/select](/quest/m3/cache-routing/select.md) so this quest does not wait on the unported ranked-reader warm policy.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Replace `Handover.tla` and `WarmSettle.tla` with pure `kio::model` state machines (using `kio::model`'s SCC liveness checker), delete `reconnect-trace-validation.md`, and retire both `.tla` specs and their `verify-*` skills (rejected: keeping TLA+ for liveness models like `WarmSettle.tla`; keeping trace validation).
- ✅ Keep `rs/moq-net/verify/route-algebra/` (Agda) for unbounded network convergence proofs.
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Decided 2026-11-29 (maintainer, on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)):
- ✅ Proceed with the reconnect and existing routing checks here without gating on the unported ranked-reader warm policy, and move `WarmSettle.tla` replacement and `.agents/skills/verify-warm/` retirement to [cache-routing/select](/quest/m3/cache-routing/select.md) so `WarmSettle.tla` retires only with equivalent `kio::model` proof (or if that quest is dropped) (rejected: gating the combined quest on [cache-routing/select](/quest/m3/cache-routing/select.md)).

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `kla` once [moq's model checks run on kla](/quest/m4/formal-invariants/kla.md) lands, liveness (handover progress only; `PullsQuiet` and `EventuallyFed` belong to [cache-routing/select](/quest/m3/cache-routing/select.md)) with `kla::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Scope:
1. **Reconnect and GOAWAY handover (`Handover.tla` replacement):** Check `moq_net::Reconnect` (and its `moq_tokio::Connection` lifecycle boundary) directly with `kla`, covering per-dial tokens (`Dials`), predecessor drain/retirement, fallback probes, redirect redials, and restart handoffs. Preserve negative witness tests for any open findings until fixed.
2. **Implicit routing/reconnect invariants outside `route-algebra`:** Extract and prove implicit invariants in `route::node` / `route::relay` state machines around the Agda-proved rank/extend/refuse core (claim lifecycle, loop freedom during transitions, stale-session demotion, two sessions to one neighbour, saturated claim costs).
3. Delete `rs/moq-net/verify/reconnect/` and `.agents/skills/verify-reconnect/` once `kla` matches or exceeds their coverage.

Public API: none. Wire: none.

## Required

- [moq's model checks run on kla](/quest/m4/formal-invariants/kla.md) - checks handover progress without TLC

## Related

- [The connect policy's state lives in one place, in both languages](/quest/m4/connect-policy-state.md) - unifies the reconnect lifecycle checked here
- [Relays pull each broadcast from a warm copy, ranked by reader](/quest/m3/cache-routing/select.md) - ports the ranked-reader warm-pull rule
- [A route's forwarding and advertising decide reachability in one place](/quest/m4/route-forward-states.md) - unifies route reachability and waiting reasons
