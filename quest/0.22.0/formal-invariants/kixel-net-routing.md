# [L] Check kixel-net routing, session turnover, and outbox coalescing with kla

## Goal

Exhaustively check `kixel-net`'s `route::relay::Router`, `route::node::Node` session turnover, and `route::node::outbox::Outbox` coalescing state machines directly with `kla` for safety on every transition and weak-fairness settling and delivery liveness after bounded churn, fixing small non-breaking counterexamples inline and keeping shortest negative witnesses plus reproducible fix issues for larger ones.

Non-goals: modifying or retiring the unbounded Agda proof in `rs/moq-net/verify/route-algebra/`, replacing sticky next-hop induction or Kani equivalence owned by [route-algebra-rust-proof](/quest/0.22.x/route-algebra-rust-proof.md), warm-pull liveness owned by [cache-routing/select](/quest/m3/cache-routing/select.md), or any public API, wire, or JS changes.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12045](https://github.com/moq-dev/moq/issues/12045). Decided 2026-12-14 (split from [moq-dev/moq#11931](https://github.com/moq-dev/moq/pull/11931)) and 2026-12-15 (maintainer, `/quest-import`): ✅ keep `Router`, `Node` session turnover, and `Outbox` coalescing together as one `[L]` quest in `formal-invariants` (rejected: splitting into separate quests per state machine).

Scope:

1. **Port `Router` search to `kla` (`rs/kixel-net/src/route/tests/multicast_search.rs`)**:
   - Replace the custom DFS and fingerprint search with `kla::Machine` and `kla::Explore` over `RelaySim` and production `route::relay::Router`.
   - Preserve existing meshes, churn bounds, batching, relative debounce deadlines, replayable traces, and safety invariants (`NoFalseEnd`, `NoRevival`, `Truthful`, `Budget`, `QuietIsSettled`).
   - Add `kla::checker(...).live(...)` with weak fairness for each continuously enabled delivery, router flush, and reader timer after the last claim or link change, checking eventual settling and delivery to every still-reachable reader.
2. **Cover the state-machine gaps documented in `rs/moq-net/verify/route-algebra/README.md`**:
   - Exercise claim lifetimes across epochs, session floors, named drains, stale-session demotion, two concurrent sessions to one neighbour, saturated claim costs, and the 32-hop limit.
   - Check forwarding loops at every transition: preserve a concrete transient-loop witness where asynchronous announcements permit one, and prove the quiet graph loop-free and requests bounded during churn.
3. **Check `route::node::Node` session turnover and reconnect**:
   - Exercise `Node` and its real stream operations across connect, receive, flush, GOAWAY, close, and reconnect (factoring pure transitions away from locks and timers as needed for cloneable state).
   - Verify old sessions lose authority, delayed withdrawals cannot end a newer incarnation, and closing one of two sessions to the same neighbour preserves surviving routes.
4. **Differentially check `route::node::outbox::Outbox`**:
   - Explore `Outbox` differentially against non-coalescing delivery to a reference peer across interleaved push, partial pop, flush, mute, epoch, and grant changes.
   - Compare peer-visible routes and claims at each marker and after drain, including required withdrawal-before-replacement order, `Edited`/`Synced` responses, and bounded pending work.
5. **Verification rigor**:
   - Assert reachability of every safety case and every liveness antecedent and outcome.
   - Exercise broken variants (mutated transitions/guards) to verify the checks fail.
   - Run the checks as ordinary Rust tests and document bounds, assumptions, and trace replay.

Public API: none. Wire: none.

## Closes

- [#12045](https://github.com/moq-dev/moq/issues/12045)

## Related

- [Prove moq-net reconnect and routing invariants with kla and retire Handover TLA+](/quest/0.22.0/formal-invariants/moq-net-reconnect-warm.md) - sibling `kla` proof quest from which this routing work was split (claimed and deleted by open [moq-dev/moq#11931](https://github.com/moq-dev/moq/pull/11931))
- [Route algebra Rust proof](/quest/0.22.x/route-algebra-rust-proof.md) - owns Agda sticky next-hop induction and Kani equivalence
- [A route's forwarding and advertising decide reachability in one place](/quest/m4/route-forward-states.md) - route reachability and waiting reasons
- [Relays pull each broadcast from a warm copy, ranked by reader](/quest/m3/cache-routing/select.md) - owns warm-pull liveness and `WarmSettle.tla` retirement
