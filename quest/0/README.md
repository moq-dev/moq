# 0: release blockers and urgent fixes

## Goal

Everything that blocks every release (a cut, a `release-plz` patch, or a
backport): broken release checks, regressions and flakes found in release-check
suites by a release check or Nightly batch, `kuic` landing-count regressions,
and urgent fixes that cannot wait for their milestone, breaking or not.

## Plan

This is the permanent first milestone in `comparePaths` sort order (`0 < 0.22.0
< 0.22.x < 0.23 < 0.24 < parked`), replacing `0-urgent` and retired `m0`.

- **Flaky disables (`quest land`):** `quest land` files merge-queue `flaky/`
  disable quests into the first milestone in `comparePaths` order (`0`, via
  `firstMilestone()`). Because merge-queue flakes are non-blocking under the
  questline's flake rule, move every merge-queue `flaky/` quest out of `0` into
  the open `test-flakes-N` epic in the active patch additive milestone
  (`0.22.x`) unless a release check or Nightly batch has also hit it.
- **Red release-gating suites:** maintainers file red release-gating suite
  blockers here manually until `kixel-ai/quest`'s `red-suites` filer ships
  (which will also target the first milestone in `comparePaths` order).
- **Pre-queue check:** before queueing any cut, backport, or `release-plz` patch
  into `release`, confirm that `main`'s `quest/0/` holds no quest (recorded in
  [Releases](/RELEASE.md#releases)).

Porting a fix onto `release` is release work, not a blocker: the fix lands on
`main` and deletes its `0` quest, and the port quest goes in the active fixes
milestone (for example `0.22.0`), so a port never blocks the backport it
describes. Signal-only suite failures (Interop, `quic-interop`,
`ietf-conformance`, Smoke, Cache, sizes, the OSS scanner, emulated legs, and
weekly tiers) go to `0.22.x` instead.
