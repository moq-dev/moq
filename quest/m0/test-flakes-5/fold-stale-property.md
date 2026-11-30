# [S] The JS fold property holds on every seed

## Goal

`js/net/src/track.test.ts`'s property test "a fold writes off only keys stale by their own successor"
(added with [moq-dev/moq#9915](https://github.com/moq-dev/moq/pull/9915)) passes on every
fast-check seed, fixed at its cause (the test's model or the fold), and a failing seed is pinned as a
regression example.

## Plan

Failed in a `just check` on 2026-11-30 at `main` (`3be969a376` plus tests/quests only) and passed in
the two reruns, so it fails about 1 run in 3 locally: `expect({ key: 1n, stale: false }).toEqual({ key: 1n, stale: true })`
at `track.test.ts` line 7962, a key the reader handed out as written off whose `staleAt` is not expired.
Seed `-1986062983`, counterexample `[50,150,[{land 0 stamped},{advance 1ms},{budget max 20},...]]` (the run's
log has the whole shrunk path). Rerun it with that seed first; it decides whether the fold hands out a key
that is not stale by its own successor, or the property's `before`/`handed` bookkeeping misses a case.

Public API: none. Wire: none.
