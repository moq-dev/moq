# [L] Cache-aware routing

## Goal

A relay discovers candidates per broadcast Instance and shares a live
track when it confirms a cheaper copy serving independent demand. It can
miss a saving. Delivery must still work over the cold route. Where a skip
link allows it, a join bypasses a PoP with no such demand. Drones with their
own uplinks pull one copy over one uplink, edges that prefer different cores
share one copy between regions, and no link carries a group twice in the
settled tree. Account for temporary copies during joins and moves. Routing
converges once demand and topology stop changing, and a broadcast nobody
reads costs no message of its own.

Non-goals: steering clients to the relay that holds a broadcast; decisions
from measured load or RTT; browsers serving copies they receive; and creating
links, since routing chooses only among the sessions an operator configured.

## Plan

Reopened 2026-11-15 (maintainer, /quest-plan on
[cache-aware multicast](https://github.com/moq-dev/moq/blob/41cc107579/quest/m2/multicast/README.md), requirement 8:
"there is a cold cost for a route and a warm cost", and routes coalesce onto
a node that says it carries a broadcast). What stands and what goes:

- ✅ An on-path join stops at the first relay already carrying the
  requested track of the Instance, with no extra discovery message
  ([requests](https://github.com/moq-dev/moq/pull/8881)).
- ✅ How a relay learns of a warm neighbour off its path is picked from
  measurements ([warmth](https://github.com/moq-dev/moq/pull/8903)), which
  [the implementation](/quest/0.24/cache-routing/select.md) then builds.
- ✅ A warm cost is strictly positive and summed from the source along the
  path the data takes. This replaces item 14's rule below, under which a
  carrier offered its copy at no cost and a hash ranked carriers.
- ✅ Warm means demand, not cache contents, and pop skipping and one uplink
  per group of drones are the two cases that must work (maintainer,
  2026-11-15, [epic](https://github.com/moq-dev/moq/blob/41cc107579/quest/m2/multicast/README.md) item 9).
- ✅ A pull moves to a cheaper warm copy only from a reader ranked below its
  own: ranked readers, which a TLA+ model shows settle (maintainer,
  2026-11-17, [moq-dev/moq#8986](https://github.com/moq-dev/moq/pull/8986);
  rejected: settled pulls). Its wire targets the first wip version after the
  lite-07 cut (decided 2026-11-20, superseding 2026-11-19). Retargeted
  2026-12-06 (maintainer, `/quest-plan` on [kixel-net](/quest/0.23/kixel-net/README.md))
  to `kixel-00-wip` (opt-in multicast-demand adverts ordered on Kixel's Route
  Stream + rank/offer on the MoQ service's `SUBSCRIBE`/answer) since
  `moq-lite-08-wip` strips relay routing. The port is
  measured and not yet built; the maintainer approved building it for its
  cost saving on 2026-12-08 (`/quest-run`), once the deployment prices
  links by latency ([select](/quest/0.24/cache-routing/select.md)). Moved from
  `0.23.x` to `0.24` on 2027-01-01 (maintainer, `/quest-plan` vision backlog
  audit) while waiting on `kixel-ai/kixel.ai`'s latency-priced links so `0.23.x`
  stays focused on unblocked Vision Bold Bets without parking warm pulls behind
  `parked/`'s cycle-cut gate.
- The non-goal of "one copy across a multi-hop sparse overlay rather than
  among direct neighbors" is dropped: a mesh is the product this serves.

The earlier Plan, items 1 to 14 (2026-11-08 to 2026-11-14), is in
`git show bf04cecfe1:quest/m3/cache-routing/README.md`. What it measured:

- Cache-aware cost was built four times before it (2026-07 to 2026-08), and
  each time two warm relays adopted each other.
- Item 4's rule rested on Babel's feasibility distance, which cannot let a
  relay join a copy at a neighbour no closer to the publisher.
- Item 14's rule settled every one of 72,000 sweep scenarios and sent about
  3.1 warm messages per reader change, but its pulls formed a cycle in 3.3%
  of churn steps, about 9 in 10 of which left a reader unfed, and its gain
  over plain path routing was never measured
  ([moq-dev/moq#8732](https://github.com/moq-dev/moq/pull/8732)). The
  maintainer stripped its wire from lite-07 on 2026-11-14
  ([moq-dev/moq#8840](https://github.com/moq-dev/moq/pull/8840)).

Load spreading among equal-cost routes is this quest's to deliver (maintainer,
2026-11-22, on [moq-dev/moq#9404](https://github.com/moq-dev/moq/pull/9404)):
a relay keeps the cold route in use on a tie, so its first pick goes by
arrival, not by a hash that spreads paths; warm pulls are what keep warm
subscriptions off cold routes and spread readers within a region.

This README's own work, once its child lands:

- End-to-end tests over real sessions, time mocked. A chain of three relays
  plus a skip link. A cold broadcast takes the skip, a reader of the same
  track on the skipped relay makes the far relay join it, and that reader
  leaving sends it back even if a different track stays live. Lose the
  shortcut and verify delivery over the remaining path. Count
  metered transfers before, during and after the move as described in
  [warm selection](/quest/0.24/cache-routing/select.md).
  Two LAN relays with their own uplinks and readers on both pull one copy
  over one uplink when the readers arrive in turn, and when they arrive at
  once, the higher-ranked relay moving onto the other's copy. The other
  uplink takes over when that one is lost.
- Docs: warm and cold costs in `doc/bin/relay/cluster.md`, and a section on
  the routing concept page, `doc/concept/routing.md`.

## Related

- Routing concept page (`doc/concept/routing.md`) - the shipped route layer and its standing decisions, including the node routes this ranks on
