# [XS] Retire the last legacy milestone, m3

## Goal

`quest/m3/` is gone: its `embedder-slots` epic sits in `0.23`, and
`quest rm` retires the milestone.

Every other legacy `m0` to `m5` quest already sits in a version-named milestone.

Non-goals: changing code or `version.json`.

## Plan

1. Run `quest mv quest/m3/embedder-slots quest/0.23/`. Its trait change is a
   public API break, and `external-sockets` requires it. The branch that
   blocked the move is deleted (maintainer, 2026-12-24), so point
   `cid-generator.md`'s "Resume from branch" at `refs/pull/10136/head`
   (`91326a6b109eb0dc0e5ad7587f12702c1eb556e0`), and update the `m3` wording in
   the epic's Plan.
2. Retire `m3` with `quest rm`, remove the drain note from
   [quest/README.md](/quest/README.md), and check that
   `git grep 'quest/m3/'` leaves only commit-pinned URLs, other repositories'
   paths, dated history, changelogs, and test fixtures.
