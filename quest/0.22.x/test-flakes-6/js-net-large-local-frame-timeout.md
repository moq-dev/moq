# [XS] Keep js/net large local frame test within Bun's 5 s limit

## Goal

`js/net/src/group.test.ts` reliably proves that local plain, compressed, streamed, and pre-compression frame writes exceed the 32 MiB receive limit well within Bun's 5 s per-test deadline during a loaded full JS test run.

Non-goals: raising Bun's test timeout, dropping any of the four local-write paths (uncompressed, compressed whole, compressed streamed, pre-compression), or weakening the 32 MiB + 1 byte receive-limit distinction.

## Plan

Imported 2026-12-15 from [moq-dev/moq#12033](https://github.com/moq-dev/moq/issues/12033) (observed during local CI on [moq-dev/moq#11619](https://github.com/moq-dev/moq/pull/11619), where `a frame written whole has no size cap, compressed or not` at `js/net/src/group.test.ts:628-660` timed out at 6.71 s against Bun's 5 s deadline).

Approach:

1. **Measure**: profile each of the four sub-cases in `js/net/src/group.test.ts:628-660` (especially the three separate 32 MiB + 1 byte deflate/inflate passes across `compressed.writeFrame`, `compressed.createFrame` + `streamed.write`, and `early.writeFrame` + `bindGroupCompression`).
2. **Eliminate redundant work**: remove redundant full-buffer deflate/inflate work or split the independent paths into focused tests (or optimize production compression overhead if profiling finds unnecessary copies) while keeping every path (uncompressed, compressed whole, compressed streamed, and pre-compression) exercised at 32 MiB + 1 byte and preserving the receive-limit boundary check.
3. **Verify**: record before/after timings and confirm every test passes comfortably under 5 s during a full `just js test` run without raising timeouts.

Public API: none. Wire: none.

## Closes

- [#12033](https://github.com/moq-dev/moq/issues/12033)
