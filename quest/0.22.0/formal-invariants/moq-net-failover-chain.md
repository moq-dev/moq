# [M] Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla

## Goal

`moq-net`'s multi-hop relay failover, standby demotion, and source-closure-versus-copy-failure state machines (`rs/moq-net/src/model/{front,origin,standby,resume,group,track}.rs` and `rs/moq-net/src/lite/subscriber.rs`) run directly as pure `klaw` / `klaw::live` checks in `cargo nextest` covering every safety and liveness case of `FailoverChain.tla` plus source-closure-before-copy-failure ordering, every unverified implicit invariant on this path is extracted and proved or refuted with a counterexample fix/quest, and `rs/moq-net/verify/failover/` plus `.claude/skills/verify-failover/` are deleted only once the `klaw` replacement passes.

Boundaries and non-goals: Rust proofs only (no hand-written `js/net` formalization until [rust2-wasm](/quest/0.23/rust2-wasm/README.md)); no new TLA+ models; coordinate with [route-forward-states](/quest/m4/route-forward-states.md) rather than duplicating its refactor; leave `ResumeReader.tla`, `StaleRecover.tla`, and `.claude/skills/verify-resume/` untouched.

## Plan

Decided 2026-12-22 (spike [moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050), `quest advise` while the maintainer was away): ✅ prove this over the [one-track feed](/quest/0.22.0/one-track-failover/README.md), once per-reader failover is gone. The scenarios and invariants below stand; `resume` in them means the front's feeder.

Decided 2026-12-22 (maintainer, [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660#issuecomment-7933918780)): ✅ split the former `moq-net-resume-failover` quest into three smaller quests, one per TLA+ spec, retiring each spec only after its `klaw` replacement on the real Rust state covers the same cases (rejected: keeping all three specs in one `[L]` quest).

Carried forward from the prior epic decisions (2026-11-28, 2026-12-01, 2026-12-12):
- Run safety checks on `klaw` and liveness (`Settles` -> `Finished \/ Stuck`) on `klaw::live` in `cargo nextest`; fix small non-breaking root causes inline and file reproducible fix quests for larger counterexamples.
- Assert a reachability witness for each invariant and liveness property so checks cannot pass vacuously.
- Fold deleted `quest/m3/verify-failover-source-closure.md` here instead of patching `FailoverChain.tla` (caused by [moq-dev/moq#9627](https://github.com/moq-dev/moq/pull/9627), commit `d973721d96` on `#9836` for reference).

Scope and missing cases from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660) owned by this quest:
- **Source-closure versus copy-failure ordering**: model a dead upstream session closing its sources before `SubscriptionCleanup::abort` fails its copies, distinct from route withdrawal, so a failure from a still-open source is the track's verdict (`Ended::Aborted` in `front.rs`) while a failure after source closure triggers failover. Assert `FailsOnlyUnroutable` (`front.end == Err` implies no route still shows) and verify a mutant that fails copies before closing sources trips the check.
- **Route failover**: exercise real `front::Front` + `resume` + `standby` transitions across multi-hop relay topologies (`C <- E <- A/B <- O`, including `Mesh` `B <- A`) covering every `FailoverChain.tla` scenario (`FailoverChain.cfg`, `Leave.cfg`, `Deaths.cfg`, `Standby.cfg`, `Return.cfg`, `EndedRead.cfg`, `Mesh.cfg`): mid-read frame `Recover` and `fetch_group`, `TrackWeak::is_held` / `Action::Forget` on ended tracks, route-health `Stall` + `Standby` `Lag` / `demoted` / `NoReturn`, and `Ended` / track-finish ordering under concurrent route loss and recovery.
  - Prove every `FailoverChain.tla` safety invariant (`CleanEndIsComplete`, `CleanEndIsDeclared`, `NoSkipWhileHeld`, `SettledIsWhole`, `NoReturn`, plus `FailsOnlyUnroutable`) and liveness (`Finished \/ Stuck` under `klaw::live` fairness).

Reusable commits from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660):
- `d81adde4fc` (`test(net): prove resume and failover with klaw`): the `Front::step` replay harness and `klaw::live` `Property::leads_to` wiring in `rs/moq-net/src/model/formal_model.rs` (plus the comment updates in `rs/moq-net/tests/integration/failover_chain.rs` and `rs/moq-net/verify/README.md`) are a minimal structural reference only; its `FrontState` drove a single linear 6-step path with no route failover or source-closure-vs-copy-failure interleaving, so rebuild the machine around real multi-route failover and source-closure ordering.

Retirement checklist (only after the `klaw` / `klaw::live` checks and their mutants/witnesses pass):
- Delete `rs/moq-net/verify/failover/{FailoverChain.tla,FailoverChain.cfg,Leave.cfg,Deaths.cfg,Standby.cfg,Return.cfg,EndedRead.cfg,Mesh.cfg}` and `.claude/skills/verify-failover/SKILL.md`.
- Update `rs/moq-net/verify/README.md` and `rs/moq-net/tests/integration/failover_chain.rs` references from `FailoverChain.tla` to the new Rust `klaw` check.
- If `rs/moq-net/verify/recover/` is already gone, also remove the now-empty `rest` leg from `.github/workflows/suite-weekly.yml` (keeping `warm`, and `resume` if still present) so `sh/tla.sh` and `sh/gh/nightly.test.py` never run an empty matrix leg.

Public API: none. Wire: none.

## Required

- [Delete per-reader failover](/quest/0.22.0/one-track-failover/delete-reader-failover.md) - leaves only the engine worth proving

## Related

- [A route's forwarding and advertising decide reachability in one place](/quest/m4/route-forward-states.md) - extends this failover machine with disappearing claims and returning routes
- [Prove moq-net stale-copy recovery and provenance with klaw and retire StaleRecover.tla](/quest/0.22.0/formal-invariants/moq-net-stale-recover.md) - sibling quest retiring `StaleRecover.tla`
- [Prove moq-net's one-track feed with klaw and retire ResumeReader.tla](/quest/0.22.0/formal-invariants/moq-net-one-track-feed.md) - sibling quest retiring `ResumeReader.tla`
