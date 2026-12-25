# [M] Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla

## Goal

`moq-net`'s multi-hop relay failover, standby demotion, and source-closure-versus-copy-failure state machines (`rs/moq-net/src/model/{front,origin,standby,resume,group,track}.rs` and `rs/moq-net/src/lite/subscriber.rs`) run directly as pure `klaw` / `klaw::live` checks in `cargo nextest` covering every safety and liveness case of `FailoverChain.tla` plus source-closure-before-copy-failure ordering, every unverified implicit invariant on this path is extracted and proved or refuted with a counterexample fix/quest, and `rs/moq-net/verify/failover/` plus `.claude/skills/verify-failover/` are deleted only once the `klaw` replacement passes.

Boundaries and non-goals: Rust proofs only (no hand-written `js/net` formalization; `js/net` relies on shared vectors and interop until a measured `rattle2` replacement exists); no new TLA+ models; coordinate with [route-forward-states](/quest/0.24/route-forward-states.md) rather than duplicating its refactor; leave `ResumeReader.tla` and `.claude/skills/verify-resume/` untouched.

## Plan

Decided 2026-12-22 (maintainer, [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660#issuecomment-7933918780) and 0.22 release audit): ✅ split the former `moq-net-resume-failover` quest into three smaller quests, one per TLA+ spec, retiring each spec only after its `klaw` replacement on the real Rust state covers the same cases (rejected: keeping all three specs in one `[L]` quest). Also closed `failover-one-track-spike` ([moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050)) on 2026-12-22: the existing multi-copy `Front` + `resume` engine stays, so prove it directly without waiting on a replacement spike.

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
- Also remove the now-empty `rest` leg from `.github/workflows/suite-weekly.yml` (keeping `warm`, and `resume` if still present) so `sh/tla.sh` and `sh/gh/nightly.test.py` never run an empty matrix leg.

Public API: none. Wire: none.

## Related

- [Writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - replaces per-viewer `resume::Reader` with writer-side `TrackLog` failover; retarget this multi-hop `klaw` check onto `TrackLog` if that quest lands first
- [A route's forwarding and advertising decide reachability in one place](/quest/0.24/route-forward-states.md) - extends this failover machine with disappearing claims and returning routes
- [Prove moq-net resume reader invariants with klaw and retire ResumeReader.tla](/quest/0.22.0/moq-net-resume-reader.md) - sibling quest retiring `ResumeReader.tla`
