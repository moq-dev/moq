# [S] Keep js/net cache sweeps on their pool's captured clock

## Goal

A `js/net` cache pool's idle sweep never fails a later test that did not create
the pool, while production expiry behavior is unchanged.

## Plan

Decided 2026-12-22 (maintainer, 0.22 release audit): ✅ stop leaky `js/net` cache pools/sweeps on test teardown (and owner close) with **no public `@moq/clock` API changes** (reversing the 2026-12-22 AFK plan to add public `Clock.sleepUntil` on `@moq/clock` solely to tolerate leaky tests in retiring hand-written `js/net`).

In `just js test`, a `Pool` left behind by an earlier test can fire its idle
sweep while a later guarded test is running (`js/net/src/lite/routed.test.ts`
failed on `now` at `js/net/src/cache.ts:55`, reached via `evictExpired` at line
204 and `sweep` at line 239).

- **Stop leaked sweeps in tests**: ensure `Pool` stops/aborts its sweep timer when its owning test/producer/session closes (or via a `using` / `afterEach` cleanup in `js/net` tests), and capture `Clock.current()` internally for `now()` if needed without adding any public `@moq/clock` API.
- **Regression test**: verify a `hostTime()` test that creates a short-expiry `Pool` and cleans up properly never trips the `@moq/clock` host-clock guard in a subsequent guarded host-clock or `Manual`-clock test.

Public API: none. Wire: none.

## Closes

- [#13070](https://github.com/moq-dev/moq/issues/13070)
