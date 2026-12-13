# [L] Prove moq-net resume, failover, and recovery invariants with kla and retire their TLA+ specs

## Goal

`moq-net`'s track resume, multi-hop failover, and stale-copy recovery state machines (`rs/moq-net/src/model/{resume,front,track}.rs`) run directly as pure `kla` machines checked in `cargo nextest` (covering safety, liveness, and source-closure-before-copy-failure), every unverified implicit invariant in these paths is extracted and proved or refuted with a counterexample fix/quest, and `ResumeReader.tla`, `FailoverChain.tla`, and `StaleRecover.tla` (along with the `verify-resume` and `verify-failover` skills) are deleted.

Boundaries and non-goals: Rust proofs only (no hand-written `js/net` formalization until [rs2ts-js](/quest/parked/rs2ts-js.md)); no new TLA+ models; coordinate with [route-forward-states](/quest/m4/route-forward-states.md) rather than duplicating its refactor.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` on finding and proving implicit invariants):
- ✅ Replace `ResumeReader.tla`, `FailoverChain.tla`, and `StaleRecover.tla` with pure `kio::model` state machines on the real Rust code and retire those `.tla` specs and skills (rejected: keeping `.tla` specs plus `resume-trace-validation.md`).
- ✅ Fold deleted `quest/m3/verify-failover-source-closure.md` here instead of patching `FailoverChain.tla` in `m3` (rejected: keeping `verify-failover-source-closure` as a TLA+ fix in `m3`).
- ✅ Fix small non-breaking root causes inline; file reproducible fix quests for larger counterexamples.

Decided 2026-12-01 (maintainer, /quest-import of [#10155](https://github.com/moq-dev/moq/issues/10155)): ✅ these checks run on `kla` once [moq's model checks run on kla](https://github.com/moq-dev/moq/pull/10047) lands, liveness (`ResumeReader.tla`'s `PROPERTIES` and failover/recovery) with `kla::live` (rejected: a liveness checker built into `kio::model`; TLC for liveness).

Carried forward from deleted `quest/m3/verify-failover-source-closure.md` (caused by [moq-dev/moq#9627](https://github.com/moq-dev/moq/pull/9627), commit `d973721d96` on `#9836` for reference):
- Model a dead upstream session closing its sources before `SubscriptionCleanup::abort` fails its copies, distinct from route withdrawal, so a failure from a still-open source is the track's verdict (`Ended::Aborted` in `front.rs`) while a failure after source closure triggers failover.
- Assert `FailsOnlyUnroutable` (`front.end == Err` implies no route still shows) and verify a mutant that fails copies before closing sources trips the check.

Decided 2026-12-03 (maintainer, `/quest-import` of [#10493](https://github.com/moq-dev/moq/issues/10493)): ✅ the replacement machines model the temporary cutoff (`track::Producer::abort_at`, lite-07 `SUBSCRIBE_ABORT`) from [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492), which `ResumeReader.tla` and `FailoverChain.tla` only approximate as `Down(t)` and `Switch` (rejected: adding a cutoff transition to the `.tla` specs this quest deletes). Cover a source that repeats its cutoff without progress and one that continues past it: the front re-asks a received copy's source once per cutoff that moved further, never for a local candidate (`front.rs` `track_ended`); `origin.rs` `TrackIo::end` cuts the logical track off at the last cutoff; `Reader::poll_end` waits on a cut copy for the front; and `learn_end` latches only clean ends. This item assumes #10492 has merged by the time this quest starts. If it closed unmerged, drop the item; if it changed shape, model what landed.

Decided 2026-12-04 (maintainer, `/quest-plan` on proving MoQ works): ✅ moved to `m3` and gated on `simplify-net-model` ([moq-dev/moq#10826](https://github.com/moq-dev/moq/pull/10826)) and resume-track-consolidation (deleted 2026-12-06 as unimplementable as planned, so that gate is removed; the idea lives on in [moq-dev/moq#10821](https://github.com/moq-dev/moq/issues/10821)) so `moq-net/src/model` is simplified and consolidated into pure state machines before proving them (rejected: running in parallel with `simplify-net-model`).

Implicit invariants to extract and check beyond existing `.tla` rules:
- Ordered reads, budgets/expiry, range edits, drops, refusals, caps, and multi-route group provenance across switches (the exact paths that historically caused multi-PR patch chains).
- Copy retention, backfill boundaries, and `Ended` / track-finish ordering under concurrent route loss and recovery.
- Verify every invariant previously in `ResumeReader.tla`, `FailoverChain.tla`, and `StaleRecover.tla` holds on the pure Rust machines (with `kla::live` replacing TLC's fairness configs), then delete `rs/moq-net/verify/{resume,failover,recover}/` and `.agents/skills/verify-{resume,failover}/` and remove their Nightly `tla` matrix legs.

Decided 2026-12-07 (maintainer, `/quest-import` of [#11099](https://github.com/moq-dev/moq/issues/11099)): ✅ model the non-aborting `max_age` cache-release path (`TrackState::let_go`, landed in [moq-dev/moq#11077](https://github.com/moq-dev/moq/pull/11077)) in the replacement `kla` resume state machine rather than patching `ResumeReader.tla` which this quest deletes (rejected: adding a `LetGo` action to `ResumeReader.tla`, matching the `#10493` precedent above). Cover an expired group whose live copy was released without aborting readers (`let_go`) so already-attached readers continue while new subscriptions refetch or observe expiry cleanly.

Decided 2026-12-12 (maintainer, `/quest-plan` on prioritizing verification): ✅ gate this quest on the four open `0.22.0` `resume.rs` bug-fix quests so the `kla` proofs target clean state machines and those fixes can still run `/verify-resume` and `/verify-failover` before retirement; assert a witness trace/reachability check for each `kla` invariant and liveness property so checks cannot pass vacuously (rejected: proving `resume.rs` while known audit/owed-gap/bounce-back/header-stall bugs remain open).

Public API: none. Wire: none.

## Required

- [Fix moq-net resume reader audit bugs (lock-held retry, unjudged time start, held recovery, expired copy)](/quest/0.22.0/resume-reader-audit-fixes.md) - fixes known `resume.rs`/`frame.rs` bugs before proving the pure state machines
- [A front's ordered read never passes a lost group a copy still owes (Rust and JS)](/quest/0.22.0/resume-owed-gap-fixes.md) - fixes known `resume.rs` owed-group ordering bugs before retiring `ResumeReader.tla`
- [Preserve in-window groups when returning to a previously capped route copy](/quest/0.22.0/resume-capped-copy-return.md) - fixes returning capped-copy backfill and checks `/verify-resume` before it retires
- [Recover route switches after header-only payload stalls without handing out expired groups](/quest/0.22.0/resume-header-stall.md) - fixes header-only stall failover and checks `/verify-resume`/`/verify-failover` before they retire

## Closes

- [#10493](https://github.com/moq-dev/moq/issues/10493)
- [#11099](https://github.com/moq-dev/moq/issues/11099)

## Related

- [A route's forwarding and advertising decide reachability in one place](/quest/m4/route-forward-states.md) - extends this failover machine with disappearing claims and returning routes
- [Recover group provenance across route switches](/quest/0.22.0/recover-group-provenance.md) - per-group delivery provenance on relay copies
