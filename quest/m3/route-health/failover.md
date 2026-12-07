# [XL] A stalled route yields to its standby

## Goal

For each track with payload demand, a relay or endpoint that opted in holds
a metadata-only subscription on its next-best route to the same Instance, and
moves the track there when the active route's delivered media falls behind
what the standby reports by more than the reader's budget: it opens a
payload subscription on that route from its first missing frame. The track
then stays on the working route. A silent death and a payload stall on a live
session, which `rs/moq-net/tests/integration/route_health.rs` pins as lost
media and as never recovered, both recover. The detection threshold (lag past
the reader's budget) is not also the recovery deadline, since the handover
starts only after the budget is spent: the target is recovery within the
budget plus one bounded, measured handover (opening the payload subscription
and its first frame). Requiring recovery inside the budget would need an
earlier trigger instead (found re-reviewing
[moq-dev/moq#9690](https://github.com/moq-dev/moq/pull/9690)). A frame the
standby reported and the active route has not delivered counts as lag from
when the standby reported it, so it triggers once the budget elapses even if
the track then goes quiet, rather than waiting for a later frame's
timestamp to widen the gap. Decided 2026-11-29 (maintainer, /quest-run): only a frame the active reader
still owes ages: one the active route gives up as stale while it keeps
delivering newer groups on time clears its evidence. Test a stale drop
followed by timely delivery that triggers no handover. Below `Front`, a shared
per-Instance copy layer deduplicates upstream pulls when tracks or fronts pick
different routes to the same Instance, so per-track failover and
[ranked-reader routing](/quest/m3/cache-routing/select.md) do not pull one
Instance twice.

## Plan

The [epic](/quest/m3/route-health/README.md) holds the decisions: comparison
as evidence, one standby per demanded track, the doubling exploration, no
return to a demoted route, per track, only for an Instance the publisher
named, and opt in.

Decided 2026-11-29 (maintainer, on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)):

- ✅ Failover owns the shared per-Instance copy layer below `Front` (rejected:
  a separate prerequisite quest). Tracks picking different routes to one
  Instance share a pull here, which
  [ranked-reader routing](/quest/m3/cache-routing/select.md) reuses once its
  warm-wire decision is made.
- ✅ Keep standby frame comparison as the primary trigger, and evaluate a
  session's `Liveness::Stale` signal as an additional rapid trigger for silent
  transport death in the silent-death measurement step below before deciding
  whether to wire it (rejected: frame comparison as the only early trigger), so
  the evaluation can distinguish dead transport from a stalled or merely quiet
  track.

- The opt-in is off by default and belongs to the node that holds the
  standby: a field in the relay's configuration and an option on the client,
  named alike in Rust, JS, and the bindings. With it off, nothing here costs
  a message or a subscription. Read the switch where a track's source is
  chosen, so a later per-broadcast switch changes one lookup.

- Each track chooses its source apart from the broadcast's shared route
  selection: the front already holds every usable route to its Instance
  (`rs/moq-net/src/model/origin.rs`, `model/front.rs`), and the router hands
  it each alternate. The maintainer permits falling back to per-broadcast
  failover if per-track proves disproportionate; say why if used.
- The move is a move between routes, which the front already makes; the
  metadata subscription only says when (decided 2026-11-16, maintainer: no
  promotion in place). It overlaps payload briefly while the new route is
  verified, and a steady standby carries none. Bound the overlap.
- Two relays deciding at once must not swap onto each other: the standby is
  never a route whose path names the relay, and a relay drops its standby
  when the standby is all it serves the track to.
- Model the ordering between the two subscriptions before building the
  move. Use the `verify-failover` skill while it exists, then its
  [code-level replacement](/quest/m3/formal-invariants/moq-net-resume-failover.md).
- Measure the interruption for a clean close, a silent death, and a payload
  stall, against today's: about 0, the 10 s idle timeout, and never. During the
  silent-death measurement, evaluate whether wiring a session's
  `Liveness::Stale` signal as an additional rapid trigger improves silent-death
  recovery without triggering on a stalled payload or merely quiet track.

Landed 2026-12-06 as [moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314)
and reverted to keep the 0.22 additive phase: the API diff against 0.22.0
found its `standby` field on `moq_origin_config` (`moq.h`) and on the UniFFI
`OriginConfig`, both breaks. Re-land the Rust standby from that PR's diff
first. Decided 2026-12-06 (maintainer, /quest-run on
[moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314)): ✅ land the
Rust standby first and build the shared per-Instance copy layer afterward in
this quest (rejected: building it in that PR); ✅ port the JS standby here
afterward (rejected: porting it in that PR).
[#10337](https://github.com/moq-dev/moq/issues/10337) and
[#10339](https://github.com/moq-dev/moq/issues/10339) stay follow-up issues.

Public API: the opt-in, in the relay's configuration and on the client,
beside the metadata subscription ([moq-dev/moq#9793](https://github.com/moq-dev/moq/pull/9793)). Wire:
none beyond it.

## Waiting

- Maintainer (action): open the API phase before the Rust standby re-lands. Check:
  `version.json` reads `"minor": "0.22"` and `"phase"` is `"api"` or `"wire"`.

## Related

- [Ranked-reader route selection](/quest/m3/cache-routing/select.md) - also changes `Front` source selection and needs copies shared when tracks choose different routes to the same Instance
