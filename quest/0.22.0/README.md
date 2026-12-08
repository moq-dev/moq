# 0.22.0: bug fixes and release ports

## Goal

Patch-safe bug fixes, regressions, post-`0.22.0` release wrap-up, recurring
on-demand cuts, and `release` backport ports for the `0.22` line (no public API
breaks and no wire changes).

## Plan

Runs first after `0` ahead of `0.22.x` additive work so shipped-code fixes and
backports ship quickly in `0.22.x` patches without blocking `release` (only `0`
gates releases).

Place a quest here when it fixes a bug or regression in shipped code, wraps up
the `0.22.0` cut, or ports a fix onto `release`, makes no public API break and
no wire change (as [Releases](/RELEASE.md#releases) defines them), and has no
`Required` prerequisite in a later milestone. After the next breaking cut
publishes and moves the recurring on-demand cut into its successor fixes
milestone (such as `0.23.0/release/cut.md`), retire this milestone with
`quest rm` once empty.
