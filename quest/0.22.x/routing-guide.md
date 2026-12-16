# [M] Explain routing and federation

## Goal

A routing concept page and practical setup guidance explain CDN tiers and
outbound local relays, including priorities, costs, and continuity.

## Plan

Moved from m1 to m3 2026-11-13 (maintainer, /quest-plan): it waits on m2
work, and no quest requires one in a later milestone, since a blocker ranks
by its own milestone. ✅ m3 (rejected: m2, where the cut would wait on it;
pulling the m2 blocker into m1). It ranks right after m2, when it can start.

The 2026-10-15 release audit kept federation guidance in m1, until the move
above. Every feature PR still fixes docs it makes stale.

Walk an outbound-only local relay through scoped admission, two-way delivery,
two uplinks, and partition/healing. Explain application-owned connection
selection and priority, and the rank lite-07 routes and claims take as
shipped ([moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987), the
draft's Routing and Resolution): drain, then priority, then cost, an
unmarked route ahead of a marked one at equal rank, and the Rendezvous Hash
that spreads equal claims.

Distinguish a relay's Node ID, a broadcast's Instance and Epoch, a claim
shown unavailable or lost, and a route. A subscription moves between claims
of one Instance; another Instance is a restart. Explain `upstream` (marked)
links, the chain a claim carries across a scoped grant, and that a
non-forwarding endpoint's claims belong to its relay. Keep economic domain
aggregation and measured link-cost policy outside the basic setup.

Use generic public examples and validate CLI/config examples against the
implemented help. Cross-link `doc/bin/relay/cluster.md` and identity guidance
without duplicating reference material.
[Route-health validation](/quest/0.22.x/route-health/README.md) adds the
failover section once this page exists.

Public API/wire: documentation only, reflecting completed implementations.

Standing route-layer decisions, moved here 2026-12-07 when the cluster-routing
epic was deleted as finished (maintainer, [moq-dev/moq#10973](https://github.com/moq-dev/moq/pull/10973)).
Its Goal shipped through [moq-dev/moq#8987](https://github.com/moq-dev/moq/pull/8987),
[moq-dev/moq#10839](https://github.com/moq-dev/moq/pull/10839), and
moq-dev/moq#10973. They restate the 2026-10-13 decisions (maintainer) for the
shipped route layer, as reopened 2026-11-15 under
[cache-aware multicast](https://github.com/moq-dev/moq/blob/41cc107579/quest/m2/multicast/README.md),
which wins where they differ. The earlier Plan is in
`git show 4e73451999:quest/m3/cluster-routing/README.md`. The concept page
states each of them, so they outlive this quest; later route work keeps them.

- One routing model serves CDN tiers, outbound local clusters, and
  application-selected peer connections. A routing node is a node that
  forwards, not every publisher, and a claim crosses a scoped grant by a
  chain. Topology changes update reachability per affected routing node
  rather than replaying every advertisement behind it, and stale copies
  cannot revive a claim after its withdrawal is known.
- Routes and claims have separate lifetimes on the ordered Announce Stream.
  A wildcard claim is a capability, not a list of live broadcasts;
  withdrawing one claim does not end other claims of its Instance.
- Applications choose connections and assign each a local priority, whether
  it reaches a CDN or a peer. A route ranks by drain, then the lowest
  priority on its path, then additive cost. Link costs are strictly positive
  (default one per link): zero is refused, and there is no hop-count
  component. Equal lite-07 claims spread by the draft's Rendezvous Hash
  (a claim from an older version compares its hop chain's length first),
  and among otherwise identical routes a node stays on its next hop.
- The first hop selects the claim's routing node; forwarded requests name it
  and aggregation preserves it.
- GOAWAY makes every route through the node draining, ranked below every
  route that avoids it and kept as a last resort while connected. Drain is a
  rank, never a saturated metric. Instant failover is not required: measure
  failure detection, routing recovery, and total interruption separately.
- A subscription moves only between claims of one Instance; another Instance
  is a restart, and neither a node's identity nor a healthy alternate grants
  permission to splice content.
- While no route reaches a claim it stays shown, unavailable, until the
  reader's debounce lets it go; route loss never manufactures an END, and
  no stale state is kept unbounded.
- The `upstream` link mark, now a route's mark, keeps CDN relays from
  shortcutting through a local network while CDN content still flows in and
  local content out, including through a peer whose own uplink died. A
  strictly cheaper marked route still wins; rank local peers above a backup
  uplink by priority to keep one copy per broadcast.
- A local per-connection `proxy` preference decides whether a connection is
  sent routes learned from other connections. Relays default on;
  applications choose per peer connection (on for redundancy, off for
  conference offload). Browser tabs stay off until the
  [Rust model runs in the browser](/quest/parked/rs2ts-js.md). Applications
  explicitly select peer connections; discovery does not dial everyone.
- Each CDN broadcast enters a local network once by configuration: local
  peers outrank a backup uplink, and origin aggregation joins the rest.
- A peer-to-peer consumer, outside this repository, owns proving that its CDN
  session and discovery stay connected and unused CDN media demand is released
  after a handoff. Peer-to-peer routing left the repository 2026-11-14
  (maintainer), and active/passive delivery health is out of scope.
- Existing mesh deployments remain supported; the full edge/core topology
  migration is independent.
- Keep regression coverage for announcement churn, idle work, active
  continuity, and retained state separately; fewer control bytes does not
  prove cheaper runtime work.
- Non-goals: measured RTT/loss pricing by default, TURN, browser transit,
  full link-state topology, cross-operator economic exchange rates, and
  administrative routing cost domains. Node routes are the cold cost that
  [cache-aware routing](/quest/0.23/cache-routing/README.md)'s per-broadcast
  warm routes rank against (decided 2026-11-08, maintainer).

## Related

- [Route wakes](/quest/m3/route-wakes.md) - local work follows affected fronts rather than the whole covered table
- [Cache-aware routing](/quest/0.23/cache-routing/README.md) - per-broadcast warm routes ranked against node routes
- [kixel-net](/quest/0.23/kixel-net/README.md) - extracts this route layer into `rs/kixel-net` and `kixel-00-wip` for `0.23`
