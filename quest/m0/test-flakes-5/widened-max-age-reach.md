# [S] widened_max_age holds its range under load

## Goal

`js/net/src/lite/widened_max_age.test.ts` passes every run under a loaded `just check` and
in Nightly's JS coverage job: the assertion at line 165 sees `[3n, 4n]`, never `[1n, 3n]`.

## Plan

Decided 2026-11-29 (maintainer, /quest-run follow-ups): ✅ plan it (rejected: drop).

Recurred after [moq-dev/moq#9607](https://github.com/moq-dev/moq/pull/9607) fixed the earlier
failure here. Seen once under full-suite load on 2026-11-29, with `[1n, 3n]` instead of
`[3n, 4n]`. [moq-dev/moq#9848](https://github.com/moq-dev/moq/pull/9848) changed this test
last, so start there: check whether the test still waits on an event or now races the
mocked clock against the widened range.

Reproduce it under load first (e.g. the test in a loop beside a CPU hog), then fix the cause.
