# [S] @moq/net's fetch-of-a-skipped-group test holds in its file

## Goal

`js/net/src/lite/publisher.test.ts` "lite-07 origin with no fill handler finds a fetched group it
skipped not found" passes every run of its file and of a loaded `just check`.

## Plan

Found 2026-11-29 by [moq-dev/moq#9954](https://github.com/moq-dev/moq/pull/9954): on `main` at
`5e9347f35e`, `bun test src/lite/publisher.test.ts` failed it 4 of 5 runs, while running it
alone with `-t` passed 5 of 5. It fails at its last assertion, serving group 2 once where it
expects twice (`served.filter((key) => key === 2n)`), so it likely depends on timing left by an
earlier test in the file or on a real-time wait. Find what the earlier tests leave running
before changing the assertion.
