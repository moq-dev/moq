# [M] Prune and consolidate js/net tests

## Goal

Consolidate and prune redundant `js/net` TypeScript tests (~94k test lines at baseline) by consolidating duplicated protocol-version and scenario matrices into table-driven tests and deleting redundant per-bug regression tests already covered by `resume.model.test.ts`, TypeScript BFS models, and shared interop tests, without weakening browser or cross-language interop coverage.

Non-goals: changing `@moq/net` public API or runtime semantics; deleting `resume.model.test.ts` or cross-language interop tests (`test/interop`).

## Plan

Baseline (2026-11-28): `js/net` holds 94,349 test lines (57.7% of the 163.6k-line package), led by:

- `src/resume.test.ts` (8,292)
- `src/track.test.ts` (7,405)
- `src/lite/publisher.test.ts` (6,301) and `src/lite/subscriber.test.ts` (5,087)
- `src/ietf/publisher.test.ts` (5,517) and `src/ietf/subscriber.test.ts` (2,099)
- `src/origin.test.ts` (3,773) and `src/integration.test.ts` (3,273)
- `src/fill.test.ts` (2,369)

Approach (following the [epic](/quest/0.22.0/prune-tests/README.md) guardrails):

1. Collapse repeated per-version and per-case setups in `lite/*.test.ts`, `ietf/*.test.ts`, `track.test.ts`, `resume.test.ts`, and `origin.test.ts` into parameterized test tables.
2. Delete narrow historical regression tests whose invariant is already proved by `resume.model.test.ts` or broader state-machine tests, even if minor helper lines lose coverage.
3. Coordinate with [Drop lite-01 through lite-04 in js/net](/quest/m4/js-drop-legacy-lite.md) (which also removes legacy lite-01..04 tests) and note [rs2ts-js](/quest/m5/rs2ts-js.md) may eventually retire the hand-written JS model altogether.
4. Benchmark and report before/after `bun test` runtime, test LOC, and `js/net` coverage in `## Validation`.

Public API: none. Wire: none.

## Related

- [Drop lite-01 through lite-04 in js/net](/quest/m4/js-drop-legacy-lite.md) - removes legacy lite-01..04 code and tests in `js/net`
- [@moq/net runs the Rust model in the browser](/quest/m5/rs2ts-js.md) - longer-term retirement of hand-written `@moq/net`
