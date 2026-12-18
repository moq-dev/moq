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
standby is off, and extend the Failure detection section of the routing
concept page (`doc/concept/routing.md`) with route health.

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
  delivered media lags what the standby reports by more than the configured
  standby duration (`origin::Config::standby: Option<Duration>`, off when
  `None`), independent of reader cache age (`max_age`), while a reader demands.
  A quiet track is not a dead one, and `largest()` values are never compared.
  (Decided 2026-12-18 by maintainer: configurable optional duration instead of
  bool + reader `max_age` / 2 s fallback.)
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

New on 2026-12-16 ([moq-dev/moq#12326](https://github.com/moq-dev/moq/pull/12326),
from [moq-dev/moq#11261](https://github.com/moq-dev/moq/issues/11261)): the same opt-in also
covers a silent publisher. While a read payload track of the identity the path resolves to has a
reader, the opted-in origin watches one other identity at the path, its rival, through a
metadata subscription per such track, and once none of those tracks shows progress for the
readers' budget while the rival reports a frame, the rival replaces the silent identity at the
path for unpinned requests, followers, and listings, readers or not, until the rival's route at
the path leaves or stops serving it, or the silent identity's route there is withdrawn or
announces a newer epoch. When neither shows progress for the patience, the probe moves to the
next identity in turn, every one at the path when the pass began, the patience doubling after
each pass, back to one budget once either shows progress. Only local broadcasts and lite-07 routes announced at the
path itself under an identity their publisher named are probed or judged: a claim covering the
path from above would start a job on demand, and an identity a session minted crossed an older
hop. Evidence stays
comparison (both quiet moves nothing), each silent track's standby first sweeps its identity's
other routes, watching each a full budget, so a healthy route behind stalled ones keeps the path,
patience follows the readers' current budget, and the verdict stays local: the lite-07 claims a
relay forwards keep their order. In both languages every handle's
front serving the identity at the path shares one verdict.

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

## Related

- [Standby bindings](/quest/0.23/route-health-standby-bindings.md) - exposing the opt-in to other languages requires a breaking release
