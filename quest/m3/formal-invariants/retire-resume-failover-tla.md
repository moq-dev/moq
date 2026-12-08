# [M] Retire ResumeReader.tla, FailoverChain.tla, and StaleRecover.tla with kla

## Goal

Every safety and liveness property in `ResumeReader.tla`, `FailoverChain.tla`, and `StaleRecover.tla`, plus source-closure-before-copy-failure ([moq-dev/moq#9627](https://github.com/moq-dev/moq/pull/9627)) and temporary cutoff (`SUBSCRIBE_ABORT`, [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)), runs directly on `rs/moq-net/src/model/{resume,front,track}.rs` via `kla` / `kla::live` in `cargo nextest`, and `rs/moq-net/verify/{resume,failover,recover}/` plus `.agents/skills/verify-{resume,failover}/` are deleted.

## Plan

Decided 2026-12-03 (maintainer, `/quest-import` of [#10493](https://github.com/moq-dev/moq/issues/10493)): ✅ model the temporary cutoff (`track::Producer::abort_at`, lite-07 `SUBSCRIBE_ABORT`) from [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) in the replacement `kla` machines instead of patching `.tla` specs.

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split out from monolithic `moq-net-resume-failover.md` as a finite, exact-parity TLA+ retirement quest.

Scope:
1. Port every safety and liveness rule from `ResumeReader.tla`, `FailoverChain.tla`, and `StaleRecover.tla` onto pure `kla` / `kla::live` state machines directly driving `rs/moq-net/src/model/{resume,front,track}.rs` (with witness reachability assertions).
2. Model source-closure-before-copy-failure ([moq-dev/moq#9627](https://github.com/moq-dev/moq/pull/9627)): a dead upstream session closes its sources before `SubscriptionCleanup::abort` fails its copies, asserting `FailsOnlyUnroutable` (`front.end == Err` implies no route still shows) and verifying a mutant that reverses the order trips the check.
3. Model temporary cutoff (`SUBSCRIBE_ABORT` / `abort_at`, [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492)): cover both a repeating cutoff without progress and progress past a cutoff (`front.rs` `track_ended`, `origin.rs` `TrackIo::end`, `Reader::poll_end`, `learn_end` latching clean ends only; drop if `#10492` closed unmerged, or match what landed).
4. Delete `rs/moq-net/verify/{resume,failover,recover}/` and `.agents/skills/verify-{resume,failover}/` and remove their Nightly `tla` matrix legs. Fix small non-breaking counterexamples inline; file issues for larger ones.

Public API: none. Wire: none.

## Closes

- [#10493](https://github.com/moq-dev/moq/issues/10493)

## Related

- [A route's forwarding and advertising decide reachability in one place](/quest/m4/route-forward-states.md) - extends this `kla` failover machine with disappearing claims and returning routes
- [Recover group provenance across route switches](/quest/m3/recover-group-provenance.md) - per-group delivery provenance on relay copies
