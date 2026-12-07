# 0-urgent: release blockers and urgent fixes

## Goal

Everything that blocks every release (a cut, a release-plz patch, or a backport):
broken release checks, regressions and flakes found in release-check suites by a
release check or Nightly batch, `kuic` landing-count regressions, and urgent fixes
that cannot wait for their milestone, breaking or not.

## Plan

This is the permanent first milestone in `comparePaths` sort order, replacing
retired `m0` so urgent work sorts before version-named milestones (`0.22.x`,
`0.23.0`).

- **Flaky disables (`quest land`):** `quest land` currently files merge-queue
  `flaky/` disable quests into the first milestone in `comparePaths` order
  (`0-urgent`, via `firstMilestone()`). Because merge-queue flakes that do not
  hit a release-check suite are non-blocking under the questline's flake rule,
  move any non-release-blocking `flaky/` quest out of `0-urgent` into the open
  `test-flakes-N` epic in the active patch milestone's `-later` wave (or keep it
  here only when it reproduces in a release-check suite).
- **Red release-gating suites:** maintainers file red release-gating suite
  blockers here manually until `kixel-ai/quest`'s `red-suites` filer ships
  (which will also target the first milestone in `comparePaths` order).
- **Pre-queue check:** before queueing any cut, backport, or `release-plz` patch
  into `release`, confirm that `main`'s `quest/0-urgent/` holds no quest
  (recorded in [Releases](/RELEASE.md#releases)).

Porting a fix onto `release` is release work, not a blocker: the fix lands on
`main` and deletes its `0-urgent` quest, and the port quest goes in the active
patch milestone (for example `0.22.x`), so a port never blocks the backport it
describes. Signal-only suite failures (Interop, `quic-interop`,
`ietf-conformance`, Smoke, Cache, sizes, the OSS scanner, emulated legs, and
weekly tiers) go to the active patch milestone's `-later` wave instead.
