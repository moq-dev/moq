# [XS] Retire the last legacy milestone, m3

## Goal

`quest/m3/` is gone: its `embedder-slots` epic sits in `0.23`, its `proxy`
quest is deleted, and `quest rm` retires the milestone.

Every other legacy `m0` to `m5` quest already sits in a version-named milestone.

Non-goals: changing code or `version.json`.

## Plan

1. Once the branch below is out of the way, run
   `quest mv quest/m3/embedder-slots quest/0.23/`. Its trait change is a public
   API break, and `external-sockets` requires it. Point `cid-generator.md`'s
   "Resume from branch" at wherever the commits then live, and update the
   `m3` wording in the epic's Plan.
2. `quest/m3/proxy/README.md` goes in its own deletion-only PR, as its Plan
   says. Its downstream wait cleared: kixel.ai deleted `quest/m1/proxy.md` on
   2026-12-10, and no downstream reads the path's absence any more.
3. Retire `m3` with `quest rm`, remove the drain note from
   [quest/README.md](/quest/README.md), and check that
   `git grep 'quest/m3/'` leaves only commit-pinned URLs, other repositories'
   paths, dated history, changelogs, and test fixtures.

## Waiting

- Maintainer: What should happen to the branch `quest/m3/embedder-slots/cid-generator`? `quest mv` counts it as a claim and refuses to move the epic, although its draft [moq-dev/moq#10136](https://github.com/moq-dev/moq/pull/10136) was closed on 2026-12-01 and the branch kept for later.
  - Delete the branch (Recommended) - GitHub keeps the same commits at `refs/pull/10136/head`, which the quest can name instead
  - Rename it outside `quest/` - keeps a visible branch, such as `embedder-slots/cid-generator`, that no longer reads as a claim
