# [M] Prove moq-net resume reader invariants with klaw and retire ResumeReader.tla

## Goal

`moq-net`'s logical track resume reader (`rs/moq-net/src/model/resume.rs`, `rs/moq-net/src/model/resume/{reader,copy,subscriber}.rs`, `rs/moq-net/src/model/skips.rs`, and `rs/moq-net/src/model/track/`) runs directly as a pure `klaw` check in `cargo nextest` covering every case and invariant of `ResumeReader.tla` plus persistent ordered reader delivery and `TrackState::let_go` cache release, every unverified implicit invariant on this path is extracted and proved or refuted with a counterexample fix/quest, and `rs/moq-net/verify/resume/` plus its Weekly/Nightly `resume` TLA+ matrix leg are deleted only once the `klaw` replacement passes.

Boundaries and non-goals: Rust proofs only (no hand-written `js/net` formalization; `js/net` relies on shared vectors and interop until a measured `rattle2` replacement exists); no new TLA+ models; leave `FailoverChain.tla` and `.claude/skills/verify-failover/` untouched.

## Plan

Decided 2026-12-22 (maintainer, [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660#issuecomment-7933918780) and 0.22 release audit): ✅ split the former `moq-net-resume-failover` quest into three smaller quests, one per TLA+ spec, retiring each spec only after its `klaw` replacement on the real Rust state covers the same cases (rejected: keeping all three specs in one `[L]` quest). Also closed `failover-one-track-spike` ([moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050)) on 2026-12-22: the existing `Front` + `resume` engine stays, so prove it directly without waiting on a replacement spike.

Decided 2026-12-24 (maintainer, `/quest-plan` agent-DX audit): ✅ closed [moq-dev/moq#12930](https://github.com/moq-dev/moq/issues/12930) (whose prototype [moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050) / [moq-dev/moq#13065](https://github.com/moq-dev/moq/pull/13065) regressed 1-reader fronts) and promoted this quest from `0.24/formal-invariants/` to `0.22.0` alongside [sim-metamorphic-cache](/quest/0.22.0/sim-metamorphic-cache.md) and [js-net-oracle-case-replay](/quest/0.22.0/js-net-oracle-case-replay.md) (rejected: running a second replacement spike; leaving in `0.24`).

Carried forward from the prior epic decisions (2026-11-28, 2026-12-01, 2026-12-07, 2026-12-12):
- Run safety checks on `klaw` and liveness/fairness checks on `klaw::live` in `cargo nextest`; fix small non-breaking root causes inline and file reproducible fix quests for larger counterexamples.
- Assert a reachability witness for each invariant and liveness property so checks cannot pass vacuously.
- Decided 2026-12-07 (maintainer, `/quest-import` of [#11099](https://github.com/moq-dev/moq/issues/11099)): ✅ model the non-aborting `max_age` cache-release path (`TrackState::let_go`, landed in [moq-dev/moq#11077](https://github.com/moq-dev/moq/pull/11077)) here rather than patching `ResumeReader.tla` (rejected: adding a `LetGo` action to `ResumeReader.tla`).
- Note on dropped [#10493](https://github.com/moq-dev/moq/issues/10493): closed as `NOT_PLANNED` after [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) and [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) removed track `abort_at` and producer `abort(err)`; dropped per the prior quest's condition.

Scope and missing cases from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660) owned by this quest:
- **Persistent ordered reader delivery**: drive a persistent production `resume::Subscriber` / `resume::Reader` across switches, two- and three-route histories (`ResumeReader.cfg`, `ThreeRoutes.cfg`), cache evictions (`Evict.cfg`), cross-copy skips (`Skip.cfg`, `SkipThree.cfg`), and both arrival and ordered reads (plus implicit invariants on budgets/expiry, range edits, drops, refusals, caps, copy retention, and backfill boundaries).
  - Prove every `ResumeReader.tla` invariant: `OnceEach`, `CleanEndIsComplete`, `EndWaitsForReplaced`, `ReplacedCapped`, `SwitchCapsAtBoundary`, `CleanEndIsDeclared`, `FailsOnlyUnroutable`, `QuietIsSettled`, and `CopiesBounded`.
  - Include mutant checks matching `Evict.cfg` with `ReArm = FALSE` (must trip `CleanEndIsComplete`) and dropping the cross-copy skip union from `Retains`' wait (must trip `QuietIsSettled`).
- **`TrackState::let_go` cache-release coverage** ([#11099](https://github.com/moq-dev/moq/issues/11099)): exercise `TrackState::let_go` (`rs/moq-net/src/model/track/state.rs`), not `Reader::let_go` alone, for an expired group whose live copy is released without aborting readers, verifying that already-attached readers continue while new subscriptions refetch or observe expiry cleanly.

Reusable commits from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660):
- `d81adde4fc` (`test(net): prove resume and failover with klaw`): the test-only `resume::Subscriber` probe helpers (`poll_group_key`, `poll_end_key` in `rs/moq-net/src/model/resume/subscriber.rs`), the `klaw::History` scaffold in `rs/moq-net/src/model/formal_model.rs`, and the `.github/workflows/suite-weekly.yml` `resume` leg removal diff are reusable starting points, but replace its vacuous `Reader::let_go` hook with real `TrackState::let_go` cache release and full persistent ordered reader coverage.

Retirement checklist (only after the `klaw` check and its mutants/witnesses pass):
- Delete `rs/moq-net/verify/resume/{ResumeReader.tla,ResumeReader.cfg,ThreeRoutes.cfg,Evict.cfg,Skip.cfg,SkipThree.cfg}`.
- Remove the `resume` leg and the `:!rs/moq-net/verify/resume` exclusion from `rest` (if `rest` still exists) in `.github/workflows/suite-weekly.yml`, keeping `sh/gh/nightly.test.py`'s `test_every_tla_leg_path_exists` passing.
- Delete `.claude/skills/verify-resume/SKILL.md`, which covers only `ResumeReader`.
- Update `rs/moq-net/verify/README.md` and `rs/moq-net/src/model/resume/test.rs` references from `ResumeReader.tla` to the new Rust `klaw` check.

Public API: none. Wire: none.

## Closes

- [#11099](https://github.com/moq-dev/moq/issues/11099)

## Related

- [Writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - deletes `resume::Reader` and proves writer-side `TrackLog` failover directly with `klaw`; if it lands first, retire this quest and `ResumeReader.tla` with it
- [Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla](/quest/0.24/formal-invariants/moq-net-failover-chain.md) - sibling quest retiring `FailoverChain.tla`
