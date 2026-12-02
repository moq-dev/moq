# [S] The declared-dependencies API report test holds up under load

## Goal

`js/common/api.test.ts`'s "a declaration resolves types from declared
dependencies only" passes under a loaded `just ci`, without a longer timeout.

## Plan

Seen once, loaded, in `just ci origin/main` on
[moq-dev/moq#9918](https://github.com/moq-dev/moq/pull/9918)'s merge head
`6e8371dd6d` (2026-12-01), whose diff touches no JS:

```
(fail) a declaration resolves types from declared dependencies only [5677.36ms]
  ^ this test timed out after 5000ms.
```

Alone on the same tree it passes, with the file's 10 tests in 9.65 s. The test
runs two full API reports (`checkReports`) over a fresh fixture, each a
TypeScript compile, against bun's default 5 s per-test timeout. Find what makes
each report slow (a fresh program per fixture, unshared lib parsing) and make
it cheap, or split the two reports so each case's own work fits.
