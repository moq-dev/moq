# 0.22.x: high-priority additive features and fixes

## Goal

Wave 1 patch-safe work for the `0.22.x` line (no public API breaks and no wire
changes): high-impact additive features and fixes that `moq.pro` (`m1`-`m2`) and
`kixel.ai` (`m1`) wait on now, post-`0.22.0` release wrap-up and recurring
on-demand cuts, `release` backport ports, and bug fixes in shipped code.

## Plan

Runs first after `0-urgent` for `0.22.x` patch releases. Automated
`just api-diff --deny` enforcement starts once
[moq-dev/moq#10802](https://github.com/moq-dev/moq/pull/10802) sets
`version.json` `phase = "additive"` on `main`; until then, reviewers enforce
the patch-safe boundary by hand. Additive work ships on demand as `0.22.x`
patch releases without breaking downstream consumers.

Place a quest here only when it makes no public API break and no wire change
(as [Releases](/RELEASE.md#releases) defines them) and has no `Required`
prerequisite in a later milestone. After the next breaking cut publishes and
moves the recurring on-demand cut into its successor patch milestone (such as
`0.23.x/release/cut.md`), retire this milestone with `quest rm` once empty.
