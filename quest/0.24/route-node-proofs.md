# [L] Prove route_node advertise == forward and waiter-wakeup completeness in Rattle MIR

## Goal

Prove in 64-bit Rattle MIR across `rattle/kixel_relay`, `rattle/kixel_node`, and `rattle/route_node` the two cross-crate routing invariants deferred from PR [#14768](https://github.com/moq-dev/moq/pull/14768), closing [#14811](https://github.com/moq-dev/moq/issues/14811):

1. **`advertise == forward` (uniform for clients and unavailability-capable routing relays, once `wire` is drained):** For every peer with the per-link unavailability capability (all clients/edges and all `SETUP`-negotiated routing relays; excluding legacy frozen `moq-lite-07` and un-negotiated previous-release routing links which keep immediate fail-fast `Unroutable`), once `RouteNode::wire(peer)` has returned `None` (no pending withdrawal or unavailability remains queued in the outbox for `peer`), every live, available claim advertised to `peer` (via `kixel_node::Node::wire` and `kixel_relay`'s reader/filings/outbox) resolves in `RouteNode::answer` / `RouteNode::decide` to `Local`, `Upstream`, or `Waiting`, and never to `Unroutable`, `Ended`, or `Unauthorized`.
2. **Waiter-wakeup completeness (no stranded tickets):** Across every `RouteNode` state transition (claims, routes, sessions, scopes, local routes, penalties, refusals, timeouts, broadcast/track releases) that can change `RouteNode::answer(id, asker)` (for any peer or for this node itself), every pending `Ticket` for `(id, asker)` is removed from `waits.pending` and emitted as `Event::Woken(ticket_id)` in `self.events` before the call returns (whether woken via `settle()`, direct `waits.wake` + `report()`, or `waits.wake_asker`).

Non-goals:
- Speculatively interning/numbering `Path`, `Identity`, and `NodeName` inside `rattle/kixel_node`'s internal maps (explicitly dropped from scope by the maintainer on 2026-12-28 until a profile proves it pays; `route_node::Names` continues numbering active broadcasts and `(broadcast, track)` pairs).
- Proving `mir2rs`, `snek js`, `rustc`, or host async I/O (Rattle proves 64-bit MIR of `core`/`alloc` and crate specs only; translation, `klaw` liveness, and multi-relay agreement remain tested).
- Changing any public Rust/JS/FFI API or wire format.

## Plan

Settled maintainer decisions (2026-12-28, [#14768](https://github.com/moq-dev/moq/pull/14768), [#14837](https://github.com/moq-dev/moq/pull/14837), and [#14811](https://github.com/moq-dev/moq/issues/14811)):
- ✅ Split `#14811` so `0.23` lands uniform client/relay `advertise == forward` symmetry in [route-node-symmetry.md](/quest/0.23/moq-net-redesign/route-node-symmetry.md) while heavy cross-crate MIR proofs land here in `0.24` off the `0.23.0` critical path, and drop unprofiled `kixel_node` map-key interning from scope (rejected: putting cross-crate MIR proofs on the `0.23.0` critical path; narrowing the proof to clients only; closing `#14811` and keeping randomized tests only).

### Current proof boundary and missing contracts

As documented in `rattle/README.md:100-126`:
- `rattle/route_node/src/node.rt:305-355` (`settle` / `tell`) proves only that if a covering claim is already in `self.touched` (or `self.is_rerouted` is set for `self.routed`), `Waits` wakes its tickets and emits `Event::Woken`; it relies on `self.node.moved()` and `self.node.changed()` without postconditions on `kixel_node`.
- `rattle/route_node/src/decide.rt` proves only non-return loop exclusion (`specs.Decided asker result`) and `RouteNode::waits` proves only local `Waits::wake` behavior.
- `rattle/kixel_node/specs/Lib.antt` currently specifies only `presented` (11 lines) and has no contracts on `Node::{toward, wire, changed, moved}` or `Outbox`.
- `rattle/kixel_relay/specs/Routes.antt` specifies route loop-freeness (`Apart`, `Held`, `Sent`, `offer_for`), but has no contracts connecting `Router`'s reader, filings, `stands.rt`, `claims.rt`, `requests.rt`, and `Router::changes` (`log.routes`, `log.broadcasts`).

### Cross-crate spec and proof architecture

- **`rattle/kixel_relay/specs/` (extend `Routes.antt` and add reader/filings/outbox `.antt` modules):**
  - Specify the relation between `Router`'s reader (`shown`), known claims/filings (`known`, `givers`, `claimants`), `stands` / `claims` / per-link unavailability exports, and request resolution (`pick_for`, `step`, `awaits`, `filed`, `ways`, `admits`), proving that for every peer with the unavailability capability (all clients/edges and all negotiated routing relays), every live, available claim exported to that peer satisfies the unified `advertise == forward` predicate established by [route-node-symmetry.md](/quest/0.23/moq-net-redesign/route-node-symmetry.md).
  - Specify `Router::follow` / `Router::changes` completeness across `take`, `catch_up`, `adopt`, `adopt_many`, `connect`, `disconnect`, `timeout`, `goaway`, `leave`, `stale`, `retract`, `take_reshape`, and `ask`:
    - `Router::take` records every affected `NodeName` in `log.routes` and either inserts every affected `Broadcast` into `log.broadcasts` immediately or queues it in `dirty` (`rattle/kixel_relay/src/shown.rt:51-93`).
    - `Router::catch_up` (`refresh()`) flushes every `dirty` broadcast into `log.broadcasts`, so after `catch_up` (and after every mutating call that runs `refresh()`), every affected route is in `log.routes` and every affected broadcast is in `log.broadcasts` whenever `pick_for`, `step`, `awaits`, `filed`, `ways`, `shows`, or `usable` can change.
- **`rattle/kixel_node/specs/Lib.antt` (and helper `.antt` modules for `node.rt` and `outbox.rt`):**
  - Add postconditions on `Node::toward`, `Node::wire`, `Node::changed`, and `Node::moved`.
  - Prove `Outbox` refinement (`rattle/kixel_node/src/outbox.rt`): coalescing, epoch scheduling, `RAW` pacing, and marker retirement preserve the router's `advertise == forward` invariant for every unavailability-capable peer (clients and negotiated routing relays, including per-link unavailability) once `Node::wire(key)` returns `None` (no pending withdrawal/unavailability remains queued).
  - Prove change-reporting refinement on `Node`: whenever any `Node` mutation can change `Node::toward`, `Node::router().ways()`, `Node::router().shows()`, or `Node::router().usable()`, a covering claim is recorded in `Node::changed()` or `Node::moved()` strictly advances once flushed/caught up (and route changes propagate to callers).
- **`rattle/route_node/specs/` (`Lib.antt`, `node.rt`, `decide.rt`, `peers.rt`, `locals.rt`, `waits.rt`, `names.rt`):**
  - Compose the `kixel_relay` and `kixel_node` postconditions through `RouteNode` to prove:
    1. **Uniform `advertise == forward` (drained outbox, capability-scoped):** For every peer with the per-link unavailability capability (all clients/edges and all negotiated routing relays), at any state where `RouteNode::wire(peer)` returns `None` (or equivalently excluding claims with a pending withdrawal/unavailability still queued in the outbox), any live, available claim advertised to `peer` yields `Local`, `Upstream`, or `Waiting` from `RouteNode::answer` / `RouteNode::decide` (never `Ended`, `Unroutable`, or `Unauthorized`).
    2. **Complete waiter wakeups (path-independent observable postcondition):** Across every `RouteNode` state transition (`connect`, `disconnect`, `recv`, `set_scope`, `revoke_scope`, `publish`, `announce`, `withdraw`, `update`, `end`, `goaway`, `leave`, `stale`, `penalize`, `refused`, `forgive`, `timeout`, `release`, `release_track`), if `RouteNode::answer(id, asker)` can differ before vs after (for any peer or for this node itself), every pending `Ticket` for `(id, asker)` is removed from `waits.pending` and emitted as `Event::Woken(ticket_id)` in `self.events` by the time the call returns. State the contract on the ticket/event postcondition itself, covering transitions that wake via `settle()` (`touched` / `Node::changed()` / `Node::moved()` / `is_rerouted`), direct `waits.wake` + `report()` (`penalize`, `refused`, `forgive`, `release`, `release_track`), and `waits.wake_asker` (`disconnect`, `rescope_peer`).
  - While editing `route_node/specs/`, also prove that each active local route keeps its broadcast's `BroadcastId` pinned in `Names` until `end()` (`rattle/README.md:114-116`) if straightforward without inflating scope.
- **Shipping `rs/kixel-net` parity note:**
  - `rs/kixel-net` remains the shipping router until a separate `rs/kixel-net` cutover retires it (`cutover-rs.md` deletes only legacy `rs/moq-net/src/{model,lite,ietf}`). Check `rattle/kixel_{relay,node}/ported.txt` on `main` when starting: if `ported.txt` and hand-written `rs/kixel-net/src/route/{relay,node,node/outbox}.rs` are still present and any proof-enabling refactor touches `.rt` source files, keep `rs/kixel-net` and `ported.txt` in hash and behavioral parity; if a separate `rs/kixel-net` cutover has already retired them, no duplicate Rust sync is required.
- **Rattle / Snek issue filing (`AGENTS.md`):**
  - File GitHub issues on `kixel-ai/rattle` for any Rattle language, compiler, stdlib, or prover gaps encountered, and on `kixel-ai/snek` for any `snek`, translation (`mir2rs`, `mir2llvm`, `snek js`), FFI, or packaging issues (include the `moq-dev/moq` crate/PR, concrete use-case, and any workaround).
- **Trust boundary & verification:**
  - Update `rattle/README.md` (`What is proven` and the proven-vs-tested table) to move `advertise == forward` (for all unavailability-capable peers once `wire` drains to `None`, noting legacy un-negotiated / `moq-lite-07` routing peers keep immediate fail-fast `Unroutable`) and waiter-wakeup completeness into the proven guarantees while keeping `mir2rs`, `rustc`, `klaw`, and multi-relay agreement accurately listed as tested.
  - Run negative mutation checks (temporarily dropping a `wake`, omitting a `changed` insertion, or removing an `advertise == forward` condition) to confirm the MIR proofs fail when an invariant is broken.
  - Run `snek prove --check` on Linux (`x86_64` or `aarch64`), refresh and upload MIR (`snek prove --write` + `snek upload` using `SNEK_R2_*` from `bws`) for every affected packaged crate (`parity`, `route_cases`, and `rs/moq-net` / `@moq/net` if cut over), and verify `snek upload --check`, `just rattle`, `just rattle-rust` (debug, release, ASan/Miri where available), and `just ci`.

Public API: none. Wire: none.

## Role

- advice - cross-crate 64-bit Rattle MIR specification and proof work across `kixel_relay`, `kixel_node`, and `route_node`

## Required

- [Unify client and relay advertise == forward symmetry in route_node and kixel_relay](/quest/0.23/moq-net-redesign/route-node-symmetry.md) - establishes the uniform client/relay invariant that this quest proves in MIR

## Closes

- [#14811](https://github.com/moq-dev/moq/issues/14811)

## Related

- [Redesign moq-net and moq-lite-08 in native Rattle for 0.23](/quest/0.23/moq-net-redesign/README.md) - parent redesign epic that introduced `route_node`
- [Port kixel-00-wip link control and Service::MoqPush to native Rattle](/quest/0.24/rattle-kixel-push/README.md) - sibling `0.24` Rattle work building on `rattle/kixel_{route,relay,node}`

## Hosts

- linux - proving cross-crate Rattle/AnTT MIR contracts with bwrap-free `snek` runs on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
