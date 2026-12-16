# [S] Keep js/common declaration report tests within Bun's 5 s limit

## Goal

Every fixture in `js/common/api.test.ts` finishes well within Bun's 5 s per-test deadline during a loaded full JS test run while preserving all TypeScript declaration spelling and deeply nested type assertions.

Non-goals: raising Bun's test timeout, skipping fixtures, or weakening declaration report assertions.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12030](https://github.com/moq-dev/moq/issues/12030) (observed during local CI on [moq-dev/moq#11619](https://github.com/moq-dev/moq/pull/11619), where the declaration spelling and nested-type fixtures timed out at 11.63 s and 5.90 s against Bun's 5 s deadline).

Approach:

1. **Profile**: measure every `checkReports` call in `js/common/api.test.ts` (isolated and pinned to one core with `taskset`) to separate TypeScript/TypeDoc cold initialization, standard-library parsing, and filesystem fixture work per test.
2. **Eliminate repeated cold setup**: share or reuse the TypeScript/TypeDoc program or standard-library setup across `checkReports` invocations (or optimize `js/common/api.ts`'s per-call overhead directly, which also benefits `just js check`) while keeping each fixture isolated and every assertion intact.
3. **Verify**: measure before/after timings for every test in `js/common/api.test.ts` and confirm all tests pass comfortably under 5 s during a full `just js test` run without raising timeouts.

Public API: none. Wire: none.

## Closes

- [#12030](https://github.com/moq-dev/moq/issues/12030)
