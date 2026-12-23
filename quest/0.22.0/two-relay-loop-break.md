# [M] Break two-relay routing loops locally without a wire change

## Goal

When the relay a broadcast came through dies in a mesh and two remaining relays switch their subscriptions to each other before retractions propagate, both relays break the mutual self-loop locally and release all subscriptions and cached groups once routes retract, without cutting real draining publishers and with no wire or public API change.

Non-goals: 3+ relay loops (for example, A -> B -> C -> A), which require carrying a `SUBSCRIBE` hop path on the wire and remain unhandled because `moq-lite-07` already shipped in `v0.22.0`; idle/stale timeouts on in-flight copies; JS (`js/net` has no relay routing or `Horizon` split-horizon failover).

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` on [moq-dev/moq#13076](https://github.com/moq-dev/moq/issues/13076)): ✅ break two-relay mutual loops locally with no wire change, noting explicitly that 3+ relay loops remain unhandled because `moq-lite-07` already shipped in `v0.22.0` (rejected: wire-breaking `SUBSCRIBE` path on `kixel-00-wip`/`moq-lite-08-wip`; idle/stale timeout on in-flight copies; leaving [moq-dev/moq#13076](https://github.com/moq-dev/moq/issues/13076) open).

Decided 2026-12-22 (maintainer, `/quest-import` on [moq-dev/moq#13223](https://github.com/moq-dev/moq/issues/13223)): ✅ fold [moq-dev/moq#13223](https://github.com/moq-dev/moq/issues/13223) into this quest and verify seed `2068225076` case `3489` alongside `#13076` without loosening `Tables::looped` (rejected: loosening `Tables::looped` now; tracking `#13223` as a separate quest). Seed `2068225076` case `3489` was proven to be the same two-relay loop across the 492 ms vs 494 ms link-collapse boundary, missed by `KNOWN` only because `Tables::looped` (`rs/moq-relay/tests/integration/fault_schedules/world.rs:77-87`) checks equal leftover counts (`upstream == downstream`) while that schedule held 3 upstream vs 2 downstream (an extra backfill subscription). Note that draft PR [moq-dev/moq#13230](https://github.com/moq-dev/moq/pull/13230) has already claimed this quest.

### Root cause on `origin/main`

Two gaps combine to let two relays (`R0` and `R2`) feed each other's in-flight track copy forever after `R1` dies:

1. **Per-session `peer_node` split-horizon gap across dual `moq-lite-07` sessions:** On `moq-lite-07` (`version.has_routes()`), `Setup` encodes `node` instead of `hop` (`rs/moq-net/src/lite/setup.rs:275-287`) and decodes `(None, Some(node))` (`rs/moq-net/src/lite/setup.rs:397-413`). As a result, `PeerSetup::poll_hop` in `Publisher::poll_serving_origin` (`rs/moq-net/src/lite/publisher.rs:252-263`) always returns `None` on `moq-lite-07`, so both `exclude` (`publisher.rs:263`) and `route.via` (`rs/moq-net/src/lite/subscriber/routed.rs:1358`, via `subscriber.via(None)` at `rs/moq-net/src/lite/subscriber.rs:1034`) fall back to the session's random local `peer_node`. That matches on a single bidirectional session, but across separate sessions to the same peer (`R0 -> R2` and `R2 -> R0`), each session has a different `peer_node` (and `route.hops` at `rs/moq-net/src/lite/subscriber/routed.rs:1336-1340` only carries the claiming relay `R1`, not the immediate peer). Thus `RouteEntry::visible_to` (`rs/moq-net/src/model/origin.rs:2037`) and `Entries::hides_from` (`rs/moq-net/src/model/origin.rs:8787`) fail to hide routes arriving on a sibling session from the same peer, and `kixel_net::route::node::State::forward` (`rs/kixel-net/src/route/node.rs:1171-1197`) only checks `keys.contains(&session)` per session tag rather than per peer relay identity.
2. **Stripped peer exclusion on fronts:** `Consumer::request` (`rs/moq-net/src/model/origin.rs:12631-12641`) only preserves `self.horizon.exclude` when `fallback && self.link != Link::Local`; otherwise it calls `Horizon::effective` (`rs/moq-net/src/model/origin.rs:2318-2329`), which strips `exclude` to `None` whenever no route covering the path currently hides from that peer. If `R2` subscribes to `R0` before `R2`'s route enters `R0`'s `RouteTable`, `R2` joins `R0`'s unfiltered plain front (`exclude: None`). When `R0` later loses `R1`, that plain front can switch its upstream onto `R2`'s own route. Once routes retract, both fronts end `Unroutable` via `Action::End` (`rs/moq-net/src/model/origin.rs:7744-7804`), which keeps wanted tracks in `FrontRunState::InFlight` (`rs/moq-net/src/model/origin.rs:6517-6527`) to drain to their copy's end. Because each relay's `InFlight` copy is fed by the other relay's `InFlight` copy, neither ends even after all edge clients leave.

### Design

1. **Use the peer's declared `NodeName::relay` on both sides of `moq-lite-07` split horizon:**
   - Read the peer's declared `NodeName::relay` (via `PeerSetup::poll_node` at `rs/moq-net/src/lite/setup.rs:541`, falling back to `peer_node.into()` when undeclared) on **both** sides: stamp `.with_via(...)` with it in `rs/moq-net/src/lite/subscriber/routed.rs:1358` and pass it to `.excluding(...)` in `Publisher::poll_serving_origin` (`rs/moq-net/src/lite/publisher.rs:252-263`). That keeps single bidirectional sessions matching while also unifying split-horizon identity across dual sessions to the same peer relay. Check whether `rs/kixel-net/src/route/node.rs:1171` (`State::forward`) should also reject forwarding back to any sibling session of the same peer relay identity.
2. **Preserve peer split-horizon exclusion on peer/upstream fronts:**
   - In `Consumer::request` (`rs/moq-net/src/model/origin.rs:12631-12641`), preserve non-`Hop::UNKNOWN` `self.horizon.exclude` whenever `self.link != Link::Local` (peer and upstream relay links), keeping `ingress: None` when `!fallback` and keeping `Horizon::effective` for `Link::Local` sessions so leaf viewers still share one plain front (`viewers_share_a_front` and `a_hop_in_a_chain_gets_its_own_front` in `rs/moq-net/src/model/origin/tests.rs:4253-4302`).
   - Update the doc comment on `Horizon::effective` (`rs/moq-net/src/model/origin.rs:2306-2317`) to reflect that peer/upstream links keep their exclusion across failover rather than relying on the peer's horizon alone.
   - Verify whether any `Action::End` / `FrontServeRun::InFlight` guard is still needed (for example, if two `Link::Local` proxying origins loop without `Link::Peer`, or if a track is already in flight when a route flaps). If `Link::Peer` / `Link::Upstream` fronts never adopt a route from their excluded peer, their `InFlight` copy can only come from a distinct upstream, so real draining publishers continue draining undisturbed while a 2-relay mutual loop can never persist past retraction.

### Verification

- Add a standalone, engine-independent integration test in `rs/moq-net/tests/integration/route_failover.rs` (alongside `a_request_into_a_routing_loop_follows_the_routes_out` at line 961) modeling a 3-relay mesh (`R0`, `R1`, `R2` with `peer_with_latency`, publisher on `R1`, readers on `R0` and `R2`) where `R1` goes down for 2.5 s (covering both simultaneous and staggered cuts, and confirming both single bidirectional and dual-session topologies). Assert that after all clients leave, `R0` and `R2` hold 0 active subscriptions to each other, and add a companion assertion that a real publisher retracting while finishing a group still drains cleanly to readers.
- Add unit tests in `rs/moq-net/src/model/origin/tests.rs` verifying that `Link::Peer`/`Link::Upstream` requests preserve `exclude` on their front even before the peer's route enters `RouteTable`, so a later route from that peer is never adopted and the front ends `Unroutable` instead of looping, while `Link::Local` viewers still share one front.
- Add a unit/integration test confirming `moq-lite-07` uses the peer's declared `NodeName::relay` for both `route.via` (`routed.rs:1358`) and `Publisher::poll_serving_origin`'s `excluding(...)` (`publisher.rs:252-263`), so `RouteEntry::visible_to` excludes that peer's routes across both single bidirectional and dual sessions.
- Delete the `#13076` entry from `KNOWN` in `rs/moq-relay/tests/integration/fault_schedules.rs` (now on `main` from [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829)) and verify both `MOQ_FAULT_SEED=1 MOQ_FAULT_CASE=208 MOQ_FAULT_CASES=1 just test fault-schedules` and `MOQ_FAULT_SEED=2068225076 MOQ_FAULT_CASE=3489 MOQ_FAULT_CASES=1 just test fault-schedules` pass. Do not loosen `Tables::looped`; if seed `2068225076` case `3489` still fails after the two-relay loop fix, file a separate issue for the extra backfill subscription.
- Check `rs/moq-net/verify/failover/FailoverChain.tla` to confirm no modeled invariant needs updating (it models a single front's failover chain without `Horizon::effective`).

Public API: none. Wire: none.

## Closes

- [#13076](https://github.com/moq-dev/moq/issues/13076)
- [#13223](https://github.com/moq-dev/moq/issues/13223)

## Related

- [moq-dev/moq#12829](https://github.com/moq-dev/moq/pull/12829) - merged simulated fault schedules that discovered the two-relay loop (`rs/moq-relay/tests/integration/fault_schedules.rs`)
- [moq-dev/moq#13230](https://github.com/moq-dev/moq/pull/13230) - draft PR implementing this quest
