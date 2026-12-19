# [S] Isolate leaked state causing js/net Announce Stream reset close code flake

## Goal

Identify and fix the cross-file leaked state causing `js/net/src/lite/connection.test.ts:1186` (`an Announce Stream the peer resets with code 7 over webtransport closes moq-lite-07 with PROTOCOL_VIOLATION`) to close with code `1` instead of `3` depending on `bun test` file order, without retries, timeouts, or looser assertions.

## Plan

Imported 2026-12-18 from [#12470](https://github.com/moq-dev/moq/issues/12470).

Context: under full `bun test` in `js/net`, `js/net/src/lite/connection.test.ts:1186` fails reproducibly (4/4) in one directory-read order with close code `1` instead of `SessionCode.ProtocolViolation` (`3`), logging `announce stream failed: Stream: remote error: 7` followed by `auth reply not sent warn: session closed`, while passing alone and under `bun test src/lite/`.

Steps:

- Bisect the `js/net` test files run ahead of `src/lite/connection.test.ts` in one `bun test` invocation to build a minimal deterministic two-file repro that produces close code `1` every run.
- Identify the leaked module-level state, global mock/clock, or unclosed background async work left behind by the preceding test file (and check sibling `js/net` tests for the same teardown leak), then fix the isolation bug at its root cause.
- Verify the minimal two-file repro fails before the fix and passes after, and run full `just js test` across multiple file orders.

Public API: none. Wire: none.

## Closes

- [#12470](https://github.com/moq-dev/moq/issues/12470)
