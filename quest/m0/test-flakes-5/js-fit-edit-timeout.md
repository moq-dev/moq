# [S] js/net fit edit test finishes under load

## Goal

`fit leaves any edit between fitted ranges one message` in
`js/net/src/lite/fit.test.ts` passes under a loaded `just check` without raising
its timeout.

## Plan

Seen 2026-11-29 on a `just check origin/main` run of
[moq-dev/moq#9919](https://github.com/moq-dev/moq/pull/9919), which does not
touch `js/net`: the test hit bun's 5000 ms default at 5463 ms, and the file's
seven tests take 7.4 s alone. Each round builds and fits 10,000 random ranges
five times; profile which step dominates (range generation, `fit`, or
`LiveRanges`) and make that code or the test's input cheaper, keeping the case
that IDs one set retires outweigh what the other leaves.
