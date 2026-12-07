# 0-urgent: release blockers and urgent fixes

## Goal

Everything that blocks every release (a cut, a release-plz patch, or a backport):
broken release checks, regressions and flakes found in release-check suites by a
release check or Nightly batch, `kuic` landing-count regressions, and urgent fixes
that cannot wait for their milestone, breaking or not.

## Plan

This is the permanent first milestone in `comparePaths` sort order, replacing
retired `m0` so urgent work sorts before version-named milestones (`0.22.x`,
`0.23.0`). `quest land` already targets the first milestone in `comparePaths`
order (`kixel-ai/quest#1391`), so bot-filed `flaky/` quests land here
automatically. Maintainers file red release-gating suite blockers in `0-urgent`
manually until `kixel-ai/quest`'s `red-suites` filer ships (which will also
target the first milestone in `comparePaths` order).

Before queueing any cut, backport, or `release-plz` patch into `release`,
confirm that `main`'s `quest/0-urgent/` holds no quest (also recorded in
[Releases](/RELEASE.md#releases)).

Porting a fix onto `release` is release work, not a blocker: the fix lands on
`main` and deletes its `0-urgent` quest, and the port quest goes in the active
patch milestone (`0.22.x`), so a port never blocks the backport it describes.
Signal-only suite failures (Interop, `quic-interop`, `ietf-conformance`, Smoke,
Cache, sizes, the OSS scanner, emulated legs, and weekly tiers) go to
`0.22.x-later` instead.
