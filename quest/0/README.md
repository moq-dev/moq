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
  `firstMilestone()`). Because merge-queue flakes are non-blocking, move every
  merge-queue `flaky/` quest out of `0` per the flake rule in
  [quest/README.md](/quest/README.md) unless a release check or Nightly batch
  has also hit it.
- **Red release-gating suites:** maintainers file red release-gating suite
  blockers here manually where [kixel-ai/quest#1989](https://github.com/kixel-ai/quest/pull/1989)'s
  main-branch filer does not cover them (`quest/m1/red-suites.md` was retired in
  [kixel-ai/quest#2491](https://github.com/kixel-ai/quest/pull/2491)).
  This includes failures in release checks such as `just test hls-player`
  that Nightly catches before a release.
  Nightly's `Tests (seeds)` runs `just test cache-oracle`, which replays the
  [regression corpus](/vectors/cache-oracle/cases/) before the seeded sweep.
- **Pre-queue check:** before queueing any cut, backport, or `release-plz` patch
  into `release`, confirm that `main`'s `quest/0/` holds no quest (recorded in
  [Releases](/RELEASE.md#releases)).
- **Temporary `0.23` legacy `rs/moq-net` waiver (decided 2026-12-29, maintainer):**
  non-security failures in legacy `rs/moq-net/src/{model,lite,ietf}` inside
  Nightly `Tests (seeds)` (`cache_oracle` `Rule::Cached`, `Rule::Ended`, and
  `Rule::Owed` breaches in [#14947](https://github.com/moq-dev/moq/issues/14947))
  and `rs sweep` route tests ([#14919](https://github.com/moq-dev/moq/issues/14919))
  are explicitly waived from `quest/0/` on `main` while `version.json` is in
  `phase = "breaking"` for `0.23` and are retired by
  [cutover-rs.md](/quest/0.23/moq-net-redesign/cutover-rs.md) deleting legacy
  `rs/moq-net/src/{model,lite,ietf}` (remove this waiver note once `cutover-rs.md`
  lands). Any `0.22.x` patch cut on `release` still checks `release`'s own suites
  independently.

Porting a fix onto `release` is release work, not a blocker: the fix lands on
`main` and deletes its `0` quest, and the port quest goes in the active fixes
and velocity milestone (`0.22.0`), so a port never blocks the backport it
describes. Signal-only suite failures (Interop, `quic-interop`,
`ietf-conformance`, Smoke, Cache, sizes, the OSS scanner, emulated legs, and
weekly tiers) follow the flake and velocity rule in
[quest/README.md](/quest/README.md) (`0.22.0`).
