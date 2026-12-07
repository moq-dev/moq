# 0.22.x: high-priority additive features and fixes

## Goal

Wave 1 patch-safe work for the `0.22.x` line (no public API breaks and no wire
changes): high-impact additive features and fixes that `moq.pro` (`m1`-`m2`) and
`kixel.ai` (`m1`) wait on now, post-`0.22.0` release wrap-up and recurring
on-demand cuts, `release` backport ports, and bug fixes in shipped code.

## Plan

Runs first after `0-urgent` while `version.json` `phase = "additive"` (Nightly
and cuts run `just api-diff --deny`). Additive work ships on demand as `0.22.x`
patch releases without breaking downstream consumers.

Place a quest here only when it makes no public API break and no wire change
(as [Releases](/RELEASE.md#releases) defines them) and has no `Required`
prerequisite in a later milestone. Once this milestone empties and the `0.23.0`
cycle moves on, retire it with `quest rm` and create `0.23.x` after `0.23.0`
publishes.
