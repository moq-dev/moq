# [M] Retire Handover.tla with kla::live

## Goal

Every safety and liveness invariant in `rs/moq-net/verify/reconnect/Handover.tla` (covering `moq_net::Reconnect`, per-dial `Dials` tokens, predecessor drain/retirement, fallback probes, redirect redials, and restart handoffs) runs directly on `rs/moq-net/src/reconnect.rs` via `kla` / `kla::live` in `cargo nextest`, and `rs/moq-net/verify/reconnect/` plus `.agents/skills/verify-reconnect/` are deleted.

## Plan

Decided 2026-11-29 (maintainer, on [moq-dev/moq#9992](https://github.com/moq-dev/moq/pull/9992)): ✅ decouple `Handover.tla` retirement from warm-pull liveness (`WarmSettle.tla` retirement lives in [warm-model-kla](/quest/m3/cache-routing/warm-model-kla.md)).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ rename from stale `moq-net-reconnect-warm.md` and narrow strictly to finite `Handover.tla` parity via `kla::live` (keeping Agda `rs/moq-net/verify/route-algebra/` intact and dropping open-ended route-layer audits here).

Scope:
- Check `moq_net::Reconnect` (and its `moq_tokio::Connection` lifecycle boundary) directly with `kla` / `kla::live` across **every** `rs/moq-net/verify/reconnect/*.cfg` scenario (`Handover.cfg`, `Dials.cfg`, and `RestartHandoff.cfg`, including `Restart::Handoff` keeping a draining predecessor serving during restart), asserting all eight invariants (`NoStaleSession`, `StatusTruthful`, `ConnectedMeansEstablished`, `OfflineMeansNothingServes`, `NoOrphan`, `PresenceBalanced`, `FirstWalkFailsFast`, `RedirectFollowed`) plus handover liveness and preserving negative witness tests for any open findings until fixed.
- Delete `rs/moq-net/verify/reconnect/` and `.agents/skills/verify-reconnect/` and remove its Nightly `tla` matrix leg. Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Related

- [The connect policy's state lives in one place, in both languages](/quest/m4/connect-policy-state.md) - unifies the reconnect lifecycle checked here
- [Warm-pull model and WarmSettle.tla retirement](/quest/m3/cache-routing/warm-model-kla.md) - retires `WarmSettle.tla` separately
