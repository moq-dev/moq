# [M] Validate route health across a multi-hop relay network

## Goal

Validate opt-in metadata standby failover across multiple relay hops.
Build on the existing coverage in `rs/moq-net/tests/integration/route_health.rs`.
Stalled video moves while healthy audio stays, a
stall with advancing control is caught, a recovered route does not take the
track back, two quiet routes stay unknown, a bottleneck shared by both routes
does not hide a working third, and relays deciding at once do not swap.
Report media overlap, control traffic, wakes, switches, and memory across
tracks, candidates, and readers. Revisit the relay's 10 s default QUIC idle
timeout with the result, since it stays the only detector wherever the
standby is off, and add a route-health section to the routing concept page.

## Plan

Decided 2026-11-15 (maintainer, /quest-plan): ✅ planned again, in m3, as the
secondary route of [cache-aware multicast](https://github.com/moq-dev/moq/blob/41cc107579/quest/m2/multicast/README.md)
(requirement 13: "don't rely on QUIC keep-alives for fast failovers"). The
first epic was deleted 2026-11-09 for want of a consumer
([moq-dev/moq#8423](https://github.com/moq-dev/moq/pull/8423)); read it with
`git show cd560bde5^:quest/m5/route-health/README.md`. Its decisions stand,
made by the maintainer on 2026-10-13 and 2026-11-02 from the stalls
[moq-dev/moq#7096](https://github.com/moq-dev/moq/pull/7096) measured:

- ✅ Evidence is comparison, never silence. Switch when the active route's
  delivered media time lags what the standby reports by more than the
  reader's max delay, or 2 s for a reader without one, while the reader
  demands. A quiet track is not a dead one, and `largest()` values are never
  compared.
- ✅ One standby per demanded track: the next-best route to the same
  Instance. Only payload demand creates a standby, so metadata observers
  never branch into a monitoring tree of their own.
- ✅ When neither route shows progress for that budget, the standby slot
  moves to the next candidate, doubling the wait per move, and nothing is
  failed.
- ✅ A demoted route never takes the track back while the working one
  delivers (2026-11-02, reversing 2026-10-13's return after recovery).
- ✅ Per track, not per session: one stalled track never fails a session.
- ✅ Only between claims of one Instance the publisher named. A minted
  Instance, as an older version or moq-transport gets, never resumes.

Decided 2026-11-15 (maintainer, on
[moq-dev/moq#8873](https://github.com/moq-dev/moq/pull/8873)): ✅ opt in,
off by default: "We wouldn't do standbys inside our CDN". A standby about
doubles a track's subscription state and sends its headers down a second
path, which a mesh on links that stall wants and a CDN tier does not. The
node that would hold the standby turns it on, a relay in its configuration
and an endpoint on its client (rejected: a standby wherever a second route
exists). Turning it on for one broadcast, so an operator can offer it there,
is a later decision that the standby
leaves room for. A node that has not opted in still finds a silent death by
the idle timeout alone and never recovers a stall on a live session.

Decided 2026-11-16 (maintainer, on
[moq-dev/moq#8882](https://github.com/moq-dev/moq/pull/8882)): ✅ the
metadata subscription and the payload subscription stay separate, and
nothing switches mode in place; the track moves as it moves between any two
routes. The epic is deferred behind the route layer: "we don't have an
immediate user".

Decided 2026-11-23 (maintainer, /quest-run): ✅ Kixel is the immediate user
the 2026-11-16 deferral lacked. Its robot failover
([kixel-ai/kixel.ai#242](https://github.com/kixel-ai/kixel.ai/pull/242)) fixes
a camera stuck on a silently dead LAN route through this epic's metadata
standby and its failover ([moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314)).

Decided 2026-11-26 (maintainer, `/quest-plan` of the HLS and lite-07 audit):
✅ move both the metadata wire/serving quest
([moq-dev/moq#9758](https://github.com/moq-dev/moq/pull/9758)) and the subscriber
API ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)) back into `m2` on
`moq-lite-07-wip`, reversing the 2026-11-25 deferral to `m3` / `lite-08-wip`
(rejected: moving only the wire into `m2` and keeping the subscriber API in
`m3`; leaving both in `m3`). `moq-hls` live and archive/VOD indexing is an
immediate consumer, and moving both avoids breaking the C `moq_subscription`
ABI after 0.22. `failover.md` and `ietf.md` stay here in `m3`.

Decided 2026-11-25 (maintainer, /quest-run): ✅ nothing refuses the mode: a
relay whose upstream is lite-06 or earlier subscribes for payload and drops
it, and moq-transport gets an extension (`ietf.md`)
for the mode (rejected: a NOT_SUPPORTED refusal).

Decided 2026-12-06 (maintainer, `/quest-plan` on [kixel-net](/quest/0.23/kixel-net/README.md)):
✅ supersedes the 2026-11-25/11-26 `ietf.md` decisions above by dropping the planned
`moq-transport` metadata-only extension (`draft-lcurley-moq-meta`, deleted `ietf.md`);
`moq-transport` stays edge-only and keeps the payload-and-drop fallback, while multi-hop
routing and failover run over `kixel-00-wip` or custom `moq-lite-08-wip` routers
(rejected: maintaining a bespoke IETF extension for metadata-only subscriptions).

New on 2026-11-15, from the prior art this is closest to:

- The standby is a route whose path does not name this node, and one that
  does not cross the hop under suspicion ranks first. A fast-reroute
  alternate often shares the failed element (RFC 7431 section 7).
- A relay stops asking its standby when the standby is the only thing it
  serves that track to, so two relays never keep each other alive (the same
  RFC's rule for its secondary).
- Use the advertised lite-07 route path for the Instance to filter standby
  candidates. Metadata-only subscriptions supply the frame evidence for a
  move. A warm offer and its data path belong to the post-lite-07
  [cache-aware routing proposal](/quest/0.23/cache-routing/select.md).

## Required

- [Explain routing and federation](/quest/0.22.x/routing-guide.md) - create the concept page before adding the route-health section
- [Recover a stalled read on an ended track](/quest/0.22.0/ended-track-stall.md) - finish local copy recovery before validating failover

## Related

- [Standby bindings](/quest/0.23/route-health-standby-bindings.md) - exposing the opt-in to other languages requires a breaking release
