# [M] Suppress dominated lite-06 transit claims in OwnClaims and batch own flushes

## Goal

Stop `moq-lite-07` relays from re-advertising strictly dominated `moq-lite-06` peer/upstream routes into the route layer as redundant minted claims and batch each `OwnClaims::feed` pass into a single `Node` flush (`ANNOUNCE_FLOOR`), preserving local publishers/clients, upstream visibility, partition failover, and stream-identity safety (without reusing minted identities across sessions or relays), with no public API or wire changes.

## Plan

Decided 2026-12-09 (maintainer, `/quest-import` of [moq-dev/moq#11212](https://github.com/moq-dev/moq/issues/11212)):

- ✅ Place in `0.22.0` (`[M]`, patch-safe internal fix with no public API or wire change, directly improving mixed `lite-06`/`lite-07` rolling upgrades).
- ✅ Suppress strictly dominated `lite-06` transit routes (`Link::Peer` / `Link::Upstream`, `node.is_none()`) in `OwnClaims` using `(Reverse(priority), lite06_hops, cost)` strict dominance, and batch `OwnClaims::feed` into a single `Node` flush (rejected: reusing minted identities across sessions or relays, which does not stop per-`NodeName` claim multiplication and violates stream-identity isolation recorded in [Route loss cause](/quest/m3/route-loss-cause.md); `(lite06_hops, node.relay)` single-bridge tie-breaking, which lets a remote `lite06_hops == 1` hub with a lower random Relay ID suppress a same-PoP bridge and removes local multi-bridge failover; `(priority, cost)` dominance alone, which leaves Wave 2 `> 1`-hop `lite-06` bridges unsuppressed when `lite-06` is hop-count priced and `lite-07` is RTT-priced; batch-only without suppression; won't-fix).

Culprit: [moq-dev/moq#8023](https://github.com/moq-dev/moq/pull/8023) (`OwnClaims` reads `NodeFilter::Own`, blind to `lite-07` routes, and flushes `Node::own` once per claim in a loop).

Verified root causes on `main`:

- `OwnClaims` (`rs/moq-net/src/model/origin.rs:8440`) reads only `NodeFilter::Own` (`entry.node.is_none()`). Even after [moq-dev/moq#11193](https://github.com/moq-dev/moq/pull/11193) demoted pre-lite-07 `Link::Peer` and `Link::Upstream` routes to `priority <= -1` (`rs/moq-net/src/lite/subscriber.rs:710`), every `lite-07` relay bordering a `lite-06` relay still adopts echoed `lite-07` broadcasts and multi-hop `lite-06` routes as its own minted claims (`NodeName = border_relay`) and floods them across the `lite-07` mesh.
- `OwnClaims::feed` (`rs/moq-net/src/model/origin.rs:4311-4331`) calls `Node::own` (`rs/kixel-net/src/route/node.rs:446-465`) in a loop, and each call runs `state.flush(self)` -> `router.drain()`, bumping the node revision and emitting a separate `ANNOUNCE_FLOOR` for every claim instead of one per pass.

Implementation guidance:

1. **Strict-dominance suppression of `lite-06` transit routes in `OwnClaims`** (mark clearly as a temporary migration guard beside `Subscriber::new`'s demotion, to delete once pre-lite-07 relays retire):
   - Keep the `lite-06` route in the local origin table so failover needs zero `lite-06` round-trips, and suppress feeding a `node.is_none()` route `E` into `route::Node` only when **all** of the following hold for some `lite-07` route `L` (`L.node.is_some()`):
     - **Transit only:** `E.link != Link::Local`. Never suppress local producers or directly connected `lite-06`/`moq-transport` clients (preserves local backup ingests and pools).
     - **Exact specificity:** `L` is at the exact same `prefix` with `L.lane.above <= E.lane.above` (never let a broader covering claim suppress a narrower broadcast).
     - **Live (`L.available`):** Unsuppress immediately at 0 ms when `L` becomes unavailable (before the 800 ms debounce). Keep `E` suppressed while `L.draining && L.available` so a clean `lite-07` `GOAWAY` roll does not divert traffic onto a non-draining `lite-06` detour (`lite-06` carries no wire drain flag).
     - **Visibility match:** If `E` is unmarked (`Link::Peer`), `L` must also be unmarked (`!L.marked`), so an `upstream` `lite-07` route never hides an unmarked `lite-06` route from another upstream.
     - **Strict rank dominance on `(Reverse(priority), lite06_hops, cost)`:**
       - Define `lite06_hops(L) = 0` when `!L.identity.is_minted()` (a real `lite-07` claim can carry non-empty `L.hops` after crossing a scoped-grant federation boundary, which is not a `lite-06` hop).
       - When `L.identity.is_minted()`, count hops before `L.node.relay` in `L.hops` (since `rs/moq-net/src/lite/subscriber/routed.rs:1000` ends `L.hops` with the claimant) and require the same non-anonymous `first_hop` (`L.hops[0] == E.hops[0]`) so two independent `lite-06` publishers at the same path cannot suppress each other.
       - Define `lite06_hops(E)` as the non-anonymous hops in `E.hops` (an anonymous-only chain with no `first_hop` is suppressed only by `!L.identity.is_minted()`, or by strictly better `(Reverse(priority), cost)`).
       - Require `(Reverse(L.link_priority()), lite06_hops(L), L.cost) < (Reverse(E.link_priority()), lite06_hops(E), E.cost)` (strictly better; no `node.relay` tie-break). Because `lite-07` hops keep `lite06_hops` invariant, non-increase `priority`, and strictly increase `cost` (`>= +1`), this forms a strict partial order (DAG) across the mesh with zero oscillation.
     - **Clean withdrawal:** When a previously advertised `E` becomes dominated (for example, as origin relays roll from `lite-06` to `lite-07`), withdraw it from `route::Node` with `Change::Ended` so the minted claim drops immediately instead of sitting in the 800 ms debounce.
   - Keep pure `lite-07` relays O(1): only re-evaluate dominance at a prefix when that prefix holds a `node.is_none() && link != Link::Local` entry.

2. **Batch `OwnClaims::feed` into a single `Node` flush:**
   - Update `Node::own` (or add `Node::own_batch`) in `rs/kixel-net/src/route/node.rs` so `OwnClaims::feed` applies all live updates and then all withdrawals under one lock and calls `state.flush(self)` once at the end, emitting one `ANNOUNCE_FLOOR` per pass instead of one per claim.

Verification:

- Add integration tests (in `rs/moq-net/tests/integration/bridged_rank.rs` or a sibling test) covering:
  - A `lite-07` broadcast echoing through a `lite-06` hub to multiple `lite-07` border relays produces zero minted claims in `lite-07`.
  - Wave 2 multi-hop `lite-06` origin: a 1-hop bridge suppresses `>= 2`-hop bridges, two same-PoP 1-hop bridges both stay live, and a remote expensive 1-hop bridge is suppressed when a same-PoP 1-hop bridge reaches it cheaper over `lite-07`.
  - Partition failover: when the dominating `lite-07` route goes unavailable, the suppressed `lite-06` bridge advertises immediately (0 ms, before 800 ms debounce); while `L.draining && L.available`, it stays suppressed.
  - Guard invariants: `Link::Local` `lite-06` clients are never suppressed; a broader `lite-07` prefix never suppresses a narrower `lite-06` route; a marked `upstream` `lite-07` route never suppresses an unmarked `Link::Peer` `lite-06` route; two independent `lite-06` publishers with different `first_hop` at the same path do not suppress each other.
  - `OwnClaims::feed` batching: withdrawing `N` own claims in one pass emits 1 `ANNOUNCE_FLOOR` (1 revision bump) instead of `N`.
- Run `just test mesh-replay` on a mixed `lite-06`/`lite-07` roll to confirm announce and `ANNOUNCE_FLOOR` counts drop sharply with zero unfed/unrouted regressions.

Public API: none. Wire: none.

## Closes

- [#11212](https://github.com/moq-dev/moq/issues/11212)

## Related

- [Route loss cause](/quest/m3/route-loss-cause.md) - records the invariant against splicing across minted identities
- [moq-dev/moq#11213](https://github.com/moq-dev/moq/issues/11213) - per-session route and announce HashMap shrinking after claim churn
