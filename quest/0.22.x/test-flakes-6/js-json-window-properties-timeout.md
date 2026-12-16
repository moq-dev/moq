# [S] Keep js/json window property test within Bun's 5 s limit

## Goal

The 256-case seeded property test in `js/json/src/window/properties.test.ts` finishes reliably well within Bun's 5 s per-test deadline during a loaded full JS test run without reducing its default seed, case count (256), or reader-mode coverage.

Non-goals: raising Bun's test timeout, shrinking `numRuns`, or weakening oracle assertions.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12032](https://github.com/moq-dev/moq/issues/12032) (observed during local CI on [moq-dev/moq#11619](https://github.com/moq-dev/moq/pull/11619), where the test timed out at 8.50 s against Bun's 5 s deadline).

Approach:

1. **Profile**: profile the 256 seeded `fast-check` runs in `js/json/src/window/properties.test.ts` (isolated and pinned to one core with `taskset`) to identify where CPU time goes across `Encoder`/`Decoder` execution, `records = [...records, ...]` / `records.slice(...)` O(N²) array copies on lines 67-73, `timeline.filter(...)` scans, and per-frame deep-equality oracle checks.
2. **Optimize redundant work**: eliminate unnecessary allocations and O(N²) oracle work in the test harness (or fix any measured scaling bottleneck in `js/json/src/window/{encoder,decoder}.ts` if profiling points to production code) while preserving the exact default seed, 256 cases, and all `following`/`late`/`lagging` oracle invariants.
3. **Verify**: record before/after timings for `js/json/src/window/properties.test.ts`, confirm a planted bug in `encoder.ts` or `decoder.ts` still fails the property test, and verify it passes comfortably within 5 s under a full `just js test` run.

Public API: none. Wire: none.

## Closes

- [#12032](https://github.com/moq-dev/moq/issues/12032)
