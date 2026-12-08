# [S] Eliminate wall-clock and loopback flake hazards in js/net connect tests

## Goal

`js/net/src/connection/connect.test.ts` passes reliably under CPU pinning and full `just check` load without raising timeouts or adding retries, after reproducing and fixing its wall-clock polling, fixed settle spins, and heavy loopback-socket setup hazards.

## Plan

Decided 2026-12-07 (maintainer, `/quest-import` of [moq-dev/moq#11001](https://github.com/moq-dev/moq/issues/11001)):
- ✅ Plan under `quest/0.22.x-later/test-flakes-6/` (rejected: closing for missing failing test names/logs). Follow [test-flakes-6](/quest/0.22.x-later/test-flakes-6/README.md) rules (one child per flake / shared fixture).

Note on scope and paths: the issue title names `js/net/src/connect.test.ts` and `js/net/src/forward.test.ts`; the actual files live under `js/net/src/connection/`. Per `test-flakes-6`'s one-child-per-fixture rule, this child targets `connect.test.ts` (which uses real `Bun.serve` loopback sockets and host wall time). `forward.test.ts` uses an in-memory `FakeSession` on a `Manual` clock with zero reproduction evidence; if `forward.test.ts` reproduces independently under load, open a separate child under `test-flakes-6` for it.

Verified flake vectors in `js/net/src/connection/connect.test.ts` to investigate and reproduce under CPU pinning (`taskset -c 0`):
- `hostTime()` + real `Bun.serve` HTTP tests (lines 153-294) polling via `until()` with a hard `200 * 5 ms = 1 s` wall-clock cap.
- `websocketOffer` (lines 703-723) spinning a fixed 100 `settle()` iterations waiting for a real loopback HTTP/WebSocket upgrade on `Bun.serve`.
- `websocketStreamLimits` (lines 754-850) opening a real loopback WebSocket + QMux session and creating 10,000 bidi + 10,000 uni streams inside Bun's 5 s default test timeout.

Reproduce before fixing (using `taskset` or slowed code under test, never host CPU load); replace wall-clock polling and fixed settle loops with event-driven awaits / `Manual` clock or lighter stream-limit verification where appropriate.

Public API: none. Wire: none.

## Closes

- [#11001](https://github.com/moq-dev/moq/issues/11001)
