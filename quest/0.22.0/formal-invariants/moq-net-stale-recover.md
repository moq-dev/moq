# [S] Prove moq-net stale-copy recovery and provenance with klaw and retire StaleRecover.tla

## Goal

`moq-net`'s stale-copy recovery and delivery-provenance state machine (`rs/moq-net/src/model/resume/recover.rs`, `rs/moq-net/src/model/track/{producer,consumer,expiry,state}.rs`, and `rs/moq-net/src/lite/subscriber.rs`) runs directly as a pure `klaw` check in `cargo nextest` covering every case and invariant of `StaleRecover.tla`, every unverified implicit invariant on this path is extracted and proved or refuted with a counterexample fix/quest, and `rs/moq-net/verify/recover/` is deleted only once the `klaw` replacement passes with non-vacuous witnesses and negative controls.

Boundaries and non-goals: Rust proofs only (no hand-written `js/net` formalization until [rust2-wasm](/quest/0.23/rust2-wasm/README.md)); no new TLA+ models; leave `ResumeReader.tla`, `FailoverChain.tla`, and `.claude/skills/verify-failover/` untouched (trim only the `StaleRecover` rows from `.claude/skills/verify-resume/SKILL.md`, deleting that skill only if `ResumeReader.tla` is already gone).

## Plan

Decided 2026-12-22 (maintainer, [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660#issuecomment-7933918780)): ✅ split the former `moq-net-resume-failover` quest into three smaller quests, one per TLA+ spec, retiring each spec only after its `klaw` replacement on the real Rust state covers the same cases (rejected: keeping all three specs in one `[L]` quest).

Carried forward from the prior epic decisions (2026-11-28, 2026-12-01, 2026-12-12):
- Run the check on `klaw` in `cargo nextest`; fix small non-breaking root causes inline and file reproducible fix quests for larger counterexamples.
- Assert a reachability witness for each invariant so checks cannot pass vacuously.

Scope and missing case from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660) owned by this quest:
- **Stale-copy provenance**: drive the real Rust state (`Recover::undelivered`, `outgrows_judging`, `excuses_old`, `poll_serving`, `Producer::judge_under`, `Consumer::judged_under`, `filled`, `stale_drop`, `expiry::settles`, `narrowest`, and `TrackState` fill recording) across single-route and two-route recovery:
  - Budget retunes (`narrowest` recorded budget vs. `current`), `OLD` drops vs. resets, preempted/credit-loss retries, live subscription delivery vs. fill delivery (`delivered = "live" | "fill"`), and route-switch adoption (`Adopt`) preserving fill vs. live provenance so a prior route's `old` cause is never conflated with a replacement route's live delivery.
  - Prove `StaleRecover.tla`'s invariants: `AnswersAsUpstream`, `AsksOnlyWhenWider`, and `BoundedRequests`.
  - Include negative controls / mutants corresponding to `StaleRecoverNoProvenance.cfg`, `Rule = "stand"`, `Rule = "ask"`, and `Recorded = "current"`, verifying each mutant trips the expected invariant.

Reusable commits from closed [moq-dev/moq#12660](https://github.com/moq-dev/moq/pull/12660):
- None of the stub model code in `d81adde4fc` covered stale-copy provenance; build the `klaw` machine fresh against the real `Recover` and `track` state. Use `d81adde4fc` only as a cleanup reference for deleting `rs/moq-net/verify/recover/` and updating `rs/moq-net/verify/README.md`.

Retirement checklist (only after the `klaw` check and its mutants/witnesses pass):
- Delete `rs/moq-net/verify/recover/{StaleRecover.tla,StaleRecover.cfg,StaleRecoverNoProvenance.cfg}`.
- Remove `StaleRecover` entries from `.claude/skills/verify-resume/SKILL.md` (delete `.claude/skills/verify-resume/SKILL.md` only if `rs/moq-net/verify/resume/` is already gone).
- Update `rs/moq-net/verify/README.md` to document the new Rust `klaw` check.
- If `rs/moq-net/verify/failover/` is already gone, also remove the now-empty `rest` leg from `.github/workflows/suite-weekly.yml` (keeping `warm`, and `resume` if still present) so `sh/tla.sh` and `sh/gh/nightly.test.py` never run an empty matrix leg.

Public API: none. Wire: none.

## Required

- [Fronts feed one logical track](/quest/0.22.0/one-track-failover/switch-fronts.md) - rewrites how `Recover` judges a cut group, which this drives directly

## Related

- [Prove moq-net's one-track feed with klaw and retire ResumeReader.tla](/quest/0.22.0/formal-invariants/moq-net-one-track-feed.md) - sibling quest retiring `ResumeReader.tla` and the rest of `verify-resume`
- [Prove moq-net multi-hop failover and source-closure ordering with klaw and retire FailoverChain.tla](/quest/0.22.0/formal-invariants/moq-net-failover-chain.md) - sibling quest retiring `FailoverChain.tla`
