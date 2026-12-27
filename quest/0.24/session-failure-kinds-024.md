# [XS] Widen @moq/stats OutcomeSchema and emit typed failure kinds on outcomes.json in 0.24

## Goal

Complete the breaking `0.24` half of [relay-session-failure-and-drain-metrics](/quest/0.23/relay-session-failure-and-drain-metrics.md): widen `@moq/stats`'s `OutcomeSchema` `"failed"` `reason` union to include `"protocol_violation"`, `"unauthorized"`, and `"too_many_requests"`, and delete the `0.23` `TEMPORARY MIGRATION` shim in `rs/moq-stats/src/produce.rs` so `outcomes.json` emits those typed failure kinds directly on individual `Outcome::Failed` records now that `0.23`+ readers tolerate unknown reasons.

Non-goals: any change to `moq_net::stats::Failure` Rust types, `moq-relay` `/metrics`, or `sessions_failed` aggregate counters (landed in `0.23`).

## Plan

Decided 2026-12-27 (maintainer): ✅ land in `0.24`'s breaking phase, one cycle after the tolerant readers ship in `0.23`, since published `0.22` readers reject an unknown reason. Never pull this into `0.23`, `0.23.0`, or `0.23.x`.

Follows the `phase = "additive"` -> `phase = "breaking"` rollout pattern established by [auth-limit-refusal-023](/quest/0.23/auth-limit-refusal-023.md) and `AGENTS.md`'s temporary migration shim rule, one cycle later (`0.23` -> `0.24`).

Steps:
- `js/stats/src/frame.ts`: add `"protocol_violation"`, `"unauthorized"`, and `"too_many_requests"` to `OutcomeSchema`'s `"failed"` `reason` `z.enum(...)` (keeping `z.catch(..., "application")`) and update `js/stats/api/index.api.md` + `js/stats/MIGRATE.md` noting that exhaustive `switch` / `Record<..., ...>` callers over `Outcome["reason"]` must handle the new kinds.
- `rs/moq-stats/src/produce.rs`: delete the `TEMPORARY MIGRATION` shim in `OutcomeTrack::write` that mapped the three new `Failure` kinds to `Failure::Application` on `outcomes.json`, and update `rs/moq-stats` and `js/stats` tests to assert round-trip decoding of the new reasons on `Outcome::Failed`.
- Run `quest gate just check` and `quest gate just api-diff js` (PR title takes `!` for the `@moq/stats` union widening).

Public API: breaking for `@moq/stats` (`Outcome` `"failed"` `reason` union gains `"protocol_violation"`, `"unauthorized"`, and `"too_many_requests"`). Wire: `outcomes.json` individual `Outcome::Failed` frames now emit the new kinds directly (tolerated by `0.23`+ Rust and JS readers via fallback to `"application"`).

## Required

- [Split session Failure kinds, expose two-phase drain-forced metrics, and log %err on Lite exits](/quest/0.23/relay-session-failure-and-drain-metrics.md) - introduces the `Failure` kinds, `0.23` readers' fallback, and temporary shim this quest removes

## Related

- [Widen @moq/auth RefusalSchema and emit limit on outcomes.json in 0.23](/quest/0.23/auth-limit-refusal-023.md) - `0.23` outcomes-track shim removal this follows
