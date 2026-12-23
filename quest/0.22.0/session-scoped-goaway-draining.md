# [M] Make GOAWAY session-scoped and stop sending DRAIN

## Goal

A peer `GOAWAY` demotes only the session that received it (marking routes learned on that session `draining` via `ROUTE` offers) without marking the peer's node draining mesh-wide or emitting `DRAIN`. A lease reconnect on a relay-to-relay session clears `draining` across the mesh as soon as the replacement session is up, while a genuine full shutdown still routes around the shutting-down relay across all parallel sessions. Published `moq-lite-07` receivers still accept `DRAIN` for mixed-version rollouts, and unpublished `kixel-00-wip` drops `DRAIN` (`0xa`) from its wire and draft.

## Plan

Decided 2026-12-23 (maintainer, `/quest-import` triage of [#13347](https://github.com/moq-dev/moq/issues/13347)): ✅ make `GOAWAY` session-scoped and stop sending `DRAIN`, keeping `DRAIN` acceptance on published `moq-lite-07` for mixed-version rollouts and dropping `DRAIN` from unpublished `kixel-00-wip` (rejected: adding a session-vs-node flag to `GOAWAY`; clearing node-wide `draining` on a newer session from the same node).

Culprit: [#10697](https://github.com/moq-dev/moq/pull/10697) (`feat(relay): drain a session whose lease asks it to reconnect`) reused empty-URI `GOAWAY` in `rs/moq-relay/src/connection.rs:582-591` (`supervise` calling `serving.reconnect(&session)`) and `rs/moq-relay/src/shutdown.rs:423-458, 593-610` (`Observer::drain`, `Serving::reconnect`, alongside normal shutdown `Serving::drain`) for healthy lease reconnects, while `Router::goaway` treated any peer `GOAWAY` as a node-wide drain.

1. **Session-scoped `Router::goaway`, no `Msg::Drain` emission, and ignore received `Msg::Drain` (`rs/kixel-net/src/route/relay.rs`, `rs/kixel-net/src/route/node/outbox.rs`)**:
   - In `rs/kixel-net/src/route/relay.rs:1475-1495` (`Router::goaway`), set `state.draining = true` and call `self.rerank(peer)` (`lines 1527-1539`) for both routing and non-routing peers instead of calling `self.drains(node, None, &mut touched)`. Because `Peer::demoted()` (`lines 814-816`) already checks `self.draining || self.stale || self.leaving`, `Here::arrive` marks only routes learned over that session `Offer.draining = true`, and `reselect` / `advertise` propagates `Offer.draining = true` downstream via `ROUTE` (`0x2`) whenever no non-draining path remains. A healthy replacement session from the same node stays non-draining immediately, and a genuine shutdown sending `GOAWAY` on every parallel session still demotes all routes through the shutting-down relay.
   - Delete `Router.draining`, `Router::drains` (`lines 2060-2078`), `Router.unnamed.1`, and the `draining` branch of `Router::forget` (`lines 2003-2008`). In `Router::recv` (`lines 1743-1757`), decode/validate `Msg::Drain { node }` (still returning `Error::Unrouted` if `node` is on no live route from `from`, and `rs/moq-net/src/lite/subscriber/routed.rs:853-857` still counts `Withdrawal::Drain`) and treat it as a no-op rather than marking `node` draining mesh-wide. Acting on a received `DRAIN` would let a not-yet-upgraded relay's lease-reconnect `DRAIN` keep poisoning healthy routes on upgraded relays across a rolling upgrade; old relays already propagate draining via `ROUTE` (`0x2`), and `verify/route-algebra/README.md` shows named drains only accelerate convergence without changing the fixed point.
   - Keep `Msg::Drain` on `pub enum Msg` (`rs/kixel-net/src/route/relay.rs:554-557`) and `pub draining: &'a BTreeSet<NodeName>` on `pub struct Here<'a>` (`lines 233-240`, passing an empty set from `Router::usable`) because both shipped in published `kixel-net` `0.1.0` (`kixel-net-v0.1.0:rs/kixel-net/src/route/relay.rs:200`) and `just api-diff --deny` checks semver compatibility under `phase = "additive"` (defer removing those public items to `0.23`).
   - Simplify `rs/kixel-net/src/route/node/outbox.rs` (`lines 254-267, 601-605`) now that `Router` never emits `Msg::Drain`, and update `rs/kixel-net/src/route/node/outbox/tests.rs:154-164`.
   - Check `rs/kixel-net/src/link/plane.rs:327-330`: like `rs/moq-net/src/lite/subscriber/route_stream.rs:355-365`, watch `going_away.poll_sent(waiter)` and call `self.stream.leave()` (`Router::leave`, `rs/kixel-net/src/route/relay.rs:1511-1525`) so a `kixel-00-wip` sender also demotes its own draining session locally without affecting parallel sessions.
   - Update module and method doc comments in `rs/kixel-net/src/route/relay.rs` and `rs/kixel-net/src/goaway.rs` (including `GoingAway` and `Handle::leave` docs that still say peer `GOAWAY` names the node draining to the mesh).

2. **Drop `DRAIN` from unpublished `kixel-00-wip` and update drafts**:
   - Remove `const DRAIN: u64 = 0xa` and `Route::Drain` from `rs/kixel-net/src/wire/route.rs:25, 99, 279-281, 341-344`, remove its encode/decode arms from `rs/kixel-net/src/link/answer.rs:170` and `rs/kixel-net/src/link/heard.rs:242`, and update `rs/kixel-net/src/wire/tests.rs:261`.
   - Keep `Wire::Drain` decode, validation, and stats accounting on published `moq-lite-07` in `rs/moq-net/src/lite/announce.rs`, `rs/moq-net/src/lite/subscriber/routed.rs:853-857`, `rs/moq-net/fixtures/lite.json:207-235`, and `js/net/src/lite/announce.ts:47, 511`.
   - Update `drafts/draft-lcurley-kixel.md:209, 440-444` to drop `DRAIN`.
   - Update `drafts/draft-lcurley-moq-lite.md:380-381, 610-616, 1004` so `GOAWAY` is session-scoped and draining propagates via `ROUTE`'s `0x2` flag, noting `DRAIN` (`0xA`) is legacy/accepted (validated and ignored) on `moq-lite-07` for mixed-version rollouts (check `drafts/draft-lcurley-moq-cluster.md:211, 323`, which already describe session-scoped `GOAWAY` ranking).

3. **Route proofs and models**:
   - Update `rs/kixel-net/verify/route-algebra/` (`README.md`, `Accelerate.agda`, `Route.agda`, `StickyRoute.agda`) and `rs/kixel-net/src/route/relay/proofs.rs:729-776` (`arrivals_as_the_algebra`) so their documentation reflects that `Router` propagates draining per-session via `L.drains` / `Offer.draining` and always passes an empty `Here::draining` set (retaining `Here::draining` only for `kixel-net` `0.1.0` semver compatibility), and verify `rs/kixel-net/src/route/tests/algebra.rs` vectors stay in sync (`ROUTE_VECTORS=write` only if vectors change). (`rs/kixel-net/verify/warm/WarmSettle.tla` does not model `DRAIN` or `GOAWAY`.)

4. **Tests and impacted suites**:
   - Update impacted `kixel-net` tests:
     - `rs/kixel-net/src/route/node/tests/turnover.rs:163-167` (`turnover`): update the `Demotion` assertion from node-wide `draining` to session-scoped `(draining || stale) && candidate.via == old.key()`.
     - `rs/kixel-net/src/route/node/tests.rs:1274-1350` (`unread_routing_neighbour_reconnect_churn_stays_bounded`): drop the `mirror.drain > 0` assertion since `goaway` now emits draining `ROUTE` updates instead of `Msg::Drain`.
     - `rs/kixel-net/src/route/tests/multicast.rs:951-984` (`the_router_gives_the_prototypes_answers`): update or justify the comparison against `multi.rs`'s old `tune.drain = true` prototype (triage verified that stopping `Msg::Drain` raises `sparse` route messages from 26 to 36 and settle rounds from 2 to 6 while reducing route messages on 3 other topologies and shifting `tiers` route choices).
   - Update impacted `moq-net` and `moq-relay` integration tests that currently expect `Withdrawal::Drain` on `goaway`:
     - `rs/moq-net/tests/integration/route_stats.rs:56-105` (`a_relay_counts_its_route_layer_per_peer_label`): assert route change/rewrite without `DRAIN` after `d_c.client.goaway(...)` (keeping `Withdrawal::Drain` receive accounting covered by `rs/moq-net/src/lite/subscriber/routed/tests.rs:1162-1167`).
     - `rs/moq-relay/tests/integration/drain_dialed.rs:234-280` (`a_draining_relay_closes_its_dialed_links_once_nothing_reads_them`): have `Mesh::told` wait for the draining route update instead of `Withdrawal::Drain`.
   - Add regression tests:
     - Lease-reconnect repro in `rs/kixel-net/src/route/relay/tests.rs` (`Mesh`): link relays 1-2 and 1-3, have 2 claim a broadcast, `goaway` the old 1-2 link at relay 1, open a replacement 1-2 link, then close the first 1-2 link; assert `draining == false` at both relays 1 and 3.
     - Genuine full shutdown with parallel sessions: relay 2 has parallel sessions to relay 1 and sends `GOAWAY` on all of them (and its other links), and relay 3 routes around relay 2 to an alternate non-draining path (`rs/kixel-net/src/route/relay/tests.rs` and `rs/kixel-net/tests/link/routing.rs:75` `a_draining_relay_is_routed_around`).
     - Mixed old/new `moq-lite-07` mesh test: a new relay accepts, validates (`Error::Unrouted` when unrouted), and counts `Wire::Drain` from an older `moq-lite-07` peer without closing the session or emitting `DRAIN`, and ignores it so an old relay's lease-reconnect `DRAIN` does not demote healthy parallel routes to that node (draining still propagates via the old relay's `ROUTE` `0x2` flag).
     - `kixel-00-wip` wire test confirming `0xa` is rejected as an unknown route message type.
   - Run `just check`, `just test interop --all`, and `just api-diff --deny`.

## Closes

- [#13347](https://github.com/moq-dev/moq/issues/13347)

## Related

- [Use Few for kixel-net Peer::told](/quest/0.22.x/kixel-net-peer-told-few.md) - also edits `rs/kixel-net/src/route/relay.rs`
- [moq-dev/moq#13303](https://github.com/moq-dev/moq/pull/13303) - open PR editing `rs/kixel-net/src/route/relay.rs`, `rs/kixel-net/src/wire/route.rs`, and `drafts/draft-lcurley-kixel.md`
- [moq-dev/moq#13336](https://github.com/moq-dev/moq/pull/13336) - open PR editing `rs/kixel-net/src/route/relay.rs`
