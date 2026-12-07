# [L] Share a standby's Instance pulls

## Goal

Rust's opt-in standby ([moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314))
moves a stalled track to another route to the same Instance, and holds that
route's source beside the front's serving one. A silent death and a payload
stall now recover within the readers' budget plus one handover
(`rs/moq-net/tests/integration/route_health.rs`). `Liveness::Stale` was
evaluated and not wired in: it demotes a silent peer's routes at about 6 s, later
than a 2 s budget, and never fires on a payload stall. The JS origin has the same
opt-in ([moq-dev/moq#10968](https://github.com/moq-dev/moq/pull/10968)). One part
of the original goal remains.

Below `Front`, a shared per-Instance copy layer deduplicates upstream pulls when
tracks or fronts pick different routes to the same Instance, so per-track
failover and [ranked-reader routing](/quest/m3/cache-routing/select.md) do not
pull one Instance twice. Today a detoured track pulls its route's copy for
itself, and another front of the same Instance reading that track over another
route pulls it again.

## Plan

Decided 2026-11-29 (maintainer, on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)):
✅ failover owns the shared per-Instance copy layer below `Front` (rejected: a
separate prerequisite quest), which
[ranked-reader routing](/quest/m3/cache-routing/select.md) reuses once its
warm-wire decision is made.

Decided 2026-12-06 (maintainer, /quest-run on
[moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314)): ✅ land the
Rust standby first and build the copy layer here (rejected: building it in
that PR); ✅ port the JS standby here (rejected: porting it in that PR).
[#10337](https://github.com/moq-dev/moq/issues/10337) and
[#10339](https://github.com/moq-dev/moq/issues/10339) stay follow-up issues.

- The Rust front holds a detour's alternate as its own source
  (`Alternate::Attached` in `rs/moq-net/src/model/front.rs`), and a route
  already materialized for the path attaches without another pull
  (`ServeState::served` in `rs/moq-net/src/model/origin.rs`). The layer keys a
  copy by Instance and track, so any front or track reading it shares one pull.

Found 2026-12-07 (agent, on [moq-dev/moq#10968](https://github.com/moq-dev/moq/pull/10968)):
every pull through one route is already shared. Fronts of any horizon asking
one route for a path take its `ServeState::served` broadcast, one front's
detours share its `held_alternates` source per route, and a broadcast serves
each track name from one copy. What stays duplicated is one Instance's track
read through two different routes, as two fronts whose horizons select
different best routes, or a detour beside another front's serving route. Sharing
that pull means a front reads a route other than the one it selected, and only
one its horizon admits: a route-choice rule.

## Waiting

- Maintainer: where should the cross-route copy sharing go, given that same-route pulls are already shared and only one Instance's track read through two different routes is still pulled twice?
  - Fold it into ranked-reader routing (Recommended) - [select.md](/quest/m3/cache-routing/select.md) already decides which route each relay pulls from, by rank and warm copy, and is waiting on its own design decision; a copy layer built first would pick routes by a rule that select.md then replaces
  - Build it here now - before pulling a track through its selected route, a front or detour reads an existing copy of the same Instance's track through any other live route its horizon admits; it changes which route a front reads ahead of select.md
  - Drop it - per-route sharing covers detours that land on a route another front already reads, and the remaining double pull costs one extra upstream subscription per detour only while two routes are in use

## Related

- [standby bindings](/quest/m3/route-health/standby-bindings.md) - libmoq and the bindings re-add the opt-in once the API phase opens
- [Ranked-reader route selection](/quest/m3/cache-routing/select.md) - also changes `Front` source selection and needs copies shared when tracks choose different routes to the same Instance
