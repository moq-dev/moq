# [M] Prove moq-net's one-track feed with klaw and retire ResumeReader.tla

## Goal

The feed that keeps a front's one logical track (the feeder in `rs/moq-net/src/model/resume/`, the groups it lends, and the plain cursors reading them) runs directly as a pure `klaw` check in `cargo nextest`. It covers what `ResumeReader.tla` promises readers, plus `TrackState::let_go` cache release and the lifetime of lent groups. Every unverified implicit invariant on this path is proved, or refuted with a counterexample fix or quest. `rs/moq-net/verify/resume/` and its Weekly/Nightly `resume` TLA+ matrix leg are deleted only once the `klaw` replacement passes.

Boundaries and non-goals: Rust proofs only (no hand-written `js/net` formalization until [rust2-wasm](/quest/0.23/rust2-wasm/README.md)); no new TLA+ models; leave `StaleRecover.tla`, `FailoverChain.tla`, and `.claude/skills/verify-failover/` untouched (delete `.claude/skills/verify-resume/SKILL.md` only if `StaleRecover.tla` is already gone, else trim only the `ResumeReader` rows).

## Plan

Decided 2026-12-22 (spike [moq-dev/moq#13050](https://github.com/moq-dev/moq/pull/13050), `quest advise` while the maintainer was away): ✅ prove the [one-track feed](/quest/0.22.0/one-track-failover/README.md) instead of the per-reader engine it replaces (rejected: proving `resume::Reader` first).

Decided 2026-12-22 (maintainer, [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660#issuecomment-7933918780)): ✅ split the former `moq-net-resume-failover` quest into three smaller quests, one per TLA+ spec, retiring each spec only after its `klaw` replacement on the real Rust state covers the same cases (rejected: keeping all three specs in one `[L]` quest).

Carried forward from the prior epic decisions (2026-11-28, 2026-12-01, 2026-12-07, 2026-12-12):
- Run safety checks on `klaw` and liveness/fairness checks on `klaw::live` in `cargo nextest`; fix small non-breaking root causes inline and file reproducible fix quests for larger counterexamples.
- Assert a reachability witness for each invariant and liveness property so checks cannot pass vacuously.
- Decided 2026-12-07 (maintainer, `/quest-import` of [#11099](https://github.com/moq-dev/moq/issues/11099)): ✅ model the non-aborting `max_age` cache-release path (`TrackState::let_go`, landed in [moq-dev/moq#11077](https://github.com/moq-dev/moq/pull/11077)) here rather than patching `ResumeReader.tla` (rejected: adding a `LetGo` action to `ResumeReader.tla`).
- Note on dropped [#10493](https://github.com/moq-dev/moq/issues/10493): closed as `NOT_PLANNED` after [moq-dev/moq#10492](https://github.com/moq-dev/moq/pull/10492) and [moq-dev/moq#10616](https://github.com/moq-dev/moq/pull/10616) removed track `abort_at` and producer `abort(err)`; dropped per the prior quest's condition.

Scope and missing cases from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660) owned by this quest:
- **Persistent reader delivery**: drive plain subscribers of one fed track across switches, two- and three-route histories (`ResumeReader.cfg`, `ThreeRoutes.cfg`), cache evictions (`Evict.cfg`), skips on different routes (`Skip.cfg`, `SkipThree.cfg`), and both arrival and ordered reads (plus implicit invariants on budgets/expiry, range edits, drops, refusals, caps, and backfill boundaries).
  - Prove the `ResumeReader.tla` invariants a reader sees: `OnceEach`, `CleanEndIsComplete`, `CleanEndIsDeclared`, `FailsOnlyUnroutable`, and `QuietIsSettled`.
  - Restate the ones about a reader's route copies for the feeder: the outgoing source is capped at the switch and drained before the track ends (`EndWaitsForReplaced`, `ReplacedCapped`, `SwitchCapsAtBoundary`), and the sources it holds are bounded (`CopiesBounded`).
  - Prove a lent group is billed to exactly one track, and one whose source is gone can still be evicted.
  - Include mutant checks: never fetching an evicted group again (must trip `CleanEndIsComplete`), and forgetting a former route's skips (must trip `QuietIsSettled`).
- **`TrackState::let_go` cache-release coverage** ([#11099](https://github.com/moq-dev/moq/issues/11099)): exercise `TrackState::let_go` (`rs/moq-net/src/model/track/state.rs`) for an expired group whose live copy is released without aborting readers, verifying that already-attached readers continue while new subscriptions refetch or observe expiry cleanly.

Reusable from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660): in `d81adde4fc`, the `klaw::History` scaffold in `rs/moq-net/src/model/formal_model.rs` and the `resume` leg removal in `.github/workflows/suite-weekly.yml`. Its reader probes go with the engine they read.

Retirement checklist (only after the `klaw` check and its mutants/witnesses pass):
- Delete `rs/moq-net/verify/resume/{ResumeReader.tla,ResumeReader.cfg,ThreeRoutes.cfg,Evict.cfg,Skip.cfg,SkipThree.cfg}`.
- Remove the `resume` leg and the `:!rs/moq-net/verify/resume` exclusion from `rest` (if `rest` still exists) in `.github/workflows/suite-weekly.yml`, keeping `sh/gh/nightly.test.py`'s `test_every_tla_leg_path_exists` passing.
- Remove `ResumeReader` entries from `.claude/skills/verify-resume/SKILL.md` (delete `.claude/skills/verify-resume/SKILL.md` if `rs/moq-net/verify/recover/` is already gone).
- Update `rs/moq-net/verify/README.md` and `rs/moq-net/src/model/resume/test.rs` references from `ResumeReader.tla` to the new Rust `klaw` check.

Public API: none. Wire: none.

## Required

- [Delete per-reader failover](/quest/0.22.0/one-track-failover/delete-reader-failover.md) - leaves only the engine worth proving

## Closes

- [#11099](https://github.com/moq-dev/moq/issues/11099)

## Related

- [Prove moq-net stale-copy recovery and provenance with klaw and retire StaleRecover.tla](/quest/0.22.0/formal-invariants/moq-net-stale-recover.md) - sibling quest retiring `StaleRecover.tla` and the rest of `verify-resume`
- [Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla](/quest/0.22.0/formal-invariants/moq-net-failover-chain.md) - sibling quest retiring `FailoverChain.tla`
