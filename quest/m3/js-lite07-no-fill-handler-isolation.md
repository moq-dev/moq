# [S] The lite-07 no-fill-handler origin test passes on its own

## Goal

The `@moq/net` test `lite-07 origin with no fill handler finds a fetched group
it skipped not found` passes when its file runs alone (`bun test src/lite`)
and in any order. It is fixed at the cause, so it no longer leans on state that
another test file leaves behind.

## Plan

Found by [moq-dev/moq#9997](https://github.com/moq-dev/moq/pull/9997). The
test fails when `bun test src/lite` runs alone, with or without that PR's
change, but passes inside `just check`. Find out which shared state it depends
on: a module-level cache, a clock, or a default left set by an earlier file.
Then decide which side is wrong, the test's setup or that state. If the
standalone result is right, the origin's no-fill-handler path has a bug that
the full suite hides. Fix that path.

Decided 2026-11-30 (maintainer, /quest-plan): ✅ m3 (rejected: m0
test-flakes, Drop), because CI is not red and only standalone runs hit it.
