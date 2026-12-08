# [L] Share a standby's Instance pulls and mirror standbys in JS

## Goal

Rust's opt-in standby ([moq-dev/moq#10314](https://github.com/moq-dev/moq/pull/10314))
moves a stalled track to another route to the same Instance, and holds that
route's source beside the front's serving one. A silent death and a payload
stall now recover within the readers' budget plus one handover
(`rs/moq-net/tests/integration/route_health.rs`). `Liveness::Stale` was
evaluated and not wired in: it demotes a silent peer's routes at about 6 s, later
than a 2 s budget, and never fires on a payload stall. Two parts of the original
goal remain.

Below `Front`, a shared `(Path, Identity)` copy layer deduplicates upstream pulls when
tracks or fronts pick different routes to the same broadcast `(Path, Identity)`, so per-track
failover and [ranked-reader routing](/quest/m3/cache-routing/warm-kixel-impl.md) do not
pull one broadcast twice (while keeping distinct paths announced under the same identity
strictly isolated, per `doc/concept/moq-lite.md`). Today a detoured track pulls its route's copy for
itself, and another front of the same `(Path, Identity)` reading that track over another
route pulls it again.

The JS origin (`js/net/src/origin.ts`, `js/net/src/resume.ts`) gets the same
opt-in, named `standby` as in Rust and the relay, with the same
behavior: a metadata standby per read payload track on the next-best route to
its Instance, a move once a frame the standby reported is missing past the
readers' max age (2 s for none), and comparison as the only evidence.

## Plan

Decided 2026-11-29 (maintainer, on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)):
✅ failover owns the shared copy layer below `Front` (rejected: a
separate prerequisite quest), keyed by `(Path, Identity, track::Key)` (clarified
2026-12-07 since `Identity` is scoped to a `Path`), which
[ranked-reader routing](/quest/m3/cache-routing/warm-kixel-impl.md) reuses once its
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
  copy by `(Path, Identity, track::Key)`, so any front or track reading that
  broadcast shares one pull without ever mixing content across distinct paths
  that reuse an `Identity`.
- Port `rs/moq-net/src/model/standby.rs` and the front's alternates to JS.
  JS has no pure front state machine, so the move rides `Front.serve` in
  `resume.ts`.

## Related

- [standby bindings](/quest/m3/route-health/standby-bindings.md) - libmoq and the bindings re-add the opt-in once the API phase opens
- [Ranked-reader route selection](/quest/m3/cache-routing/warm-kixel-impl.md) - also changes `Front` source selection and needs copies shared by `(Path, Identity, track::Key)` when tracks choose different routes to the same broadcast
