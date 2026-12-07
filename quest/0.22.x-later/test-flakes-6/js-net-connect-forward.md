# [S] Eliminate wall-clock and loopback flake hazards in js/net connect and forward tests

## Goal

`js/net/src/connection/connect.test.ts` and `js/net/src/connection/forward.test.ts` pass reliably under CPU pinning and full `just check` load without raising timeouts or adding retries, after reproducing and fixing wall-clock polling, fixed microtask/settle spins, and heavy loopback-socket setup hazards.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11001](https://github.com/moq-dev/moq/issues/11001)):
- ✅ Plan under `quest/0.22.x-later/test-flakes-6/` (rejected: closing for missing failing test names/logs). Follow [test-flakes-6](/quest/0.22.x-later/test-flakes-6/README.md) rules.

Note on paths: the issue title names `js/net/src/connect.test.ts` and `js/net/src/forward.test.ts`; the actual files are `js/net/src/connection/connect.test.ts` and `js/net/src/connection/forward.test.ts`.

Verified flake vectors to investigate and reproduce under CPU pinning (`taskset -c 0`):
- `js/net/src/connection/connect.test.ts`:
  - `hostTime()` + real `Bun.serve` HTTP tests (lines 153-294) polling via `until()` with a hard `200 * 5 ms = 1 s` wall-clock cap.
  - `websocketOffer` (lines 703-723) spinning a fixed 100 `settle()` iterations waiting for a real loopback HTTP/WebSocket upgrade on `Bun.serve`.
  - `websocketStreamLimits` (lines 754-850) opening a real loopback WebSocket + QMux session and creating 10,000 bidi + 10,000 uni streams inside Bun's 5 s default test timeout.
- `js/net/src/connection/forward.test.ts`: uses in-memory `FakeSession` + `Manual` clock with fixed `settle()` microtask spins (lines 663-664); verify whether it fails under `taskset -c 0` or shared-worker load.

Reproduce before fixing (using `taskset` or slowed code under test, never host CPU load); replace wall-clock polling and fixed settle loops with event-driven awaits / `Manual` clock or lighter stream-limit verification where appropriate.

Public API: none. Wire: none.

## Closes

- [#11001](https://github.com/moq-dev/moq/issues/11001)
