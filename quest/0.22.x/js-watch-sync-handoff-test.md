# [XS] Add sync handoff guard test and clean stale Timeline quest text

## Goal

`js/watch/src/sync.test.ts` pins the `this.owner === part` handoff guard at `js/watch/src/sync.ts:245` with a discriminating unit test (or removes the branch if proven unreachable), and `quest/m4/plan-watch-worker.md` no longer references the reverted `Timeline` type.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11002](https://github.com/moq-dev/moq/issues/11002)):
- ✅ Plan in `0.22.x-later` (rejected: closing as minor cleanup).

Implementation guidance:
- Inspect `js/watch/src/sync.ts:243-245,274-279` and the original diff of PR [moq-dev/moq#9688](https://github.com/moq-dev/moq/pull/9688) (reverted in [moq-dev/moq#10942](https://github.com/moq-dev/moq/pull/10942)): verify whether removing `this.owner === part` changes any observable behavior (for example, owner tie-breaking or behavior after `end()`). Add a unit test in `js/watch/src/sync.test.ts` that fails without the guard, or simplify the guard if it is genuinely redundant.
- Update `quest/m4/plan-watch-worker.md:87` to remove the stale reference to the reverted `Timeline` type (aligning with `quest/0.23.0/watch-sync-broadcasts.md:83-96`).

Public API: none. Wire: none.

## Closes

- [#11002](https://github.com/moq-dev/moq/issues/11002)
