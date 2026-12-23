# [S] Keep js/net cache sweeps on their pool's captured clock

## Goal

A `js/net` cache pool's idle sweep never fails a later test that did not create
the pool, while production expiry behavior is unchanged.

## Plan

Decided 2026-12-22 (afk, /quest-afk): add `Clock.sleepUntil` on `@moq/clock`
(attributing host timers to the captured `Clock`'s owner, mirroring `hostNow`)
and capture `Clock.current()` on `Pool` construction: protects tests that do
not close producers across both consecutive host-clock tests and `Manual`-clock
tests, at the cost of one additive public `Clock` method (rejected: stop sweep
on owner close; guard ambient `sleepUntil` from `js/net`, which cannot detect a
test change on the shared `host` backend).

In `just js test`, a `Pool` left behind by an earlier test can fire its idle
sweep while a later guarded test is running (`js/net/src/lite/routed.test.ts`
failed on `now` at `js/net/src/cache.ts:55`, reached via `evictExpired` at line
204 and `sweep` at line 239). Because `Pool.now()` and `Pool.#arm()` read the
ambient module-level `now()` and `sleepUntil()`, the `@moq/clock` host-clock
guard blames the running test. Capturing `Clock.current()` for `now()` alone is
not enough: if `#arm()` still calls ambient `sleepUntil()`, a sweep firing
during a later guarded host-clock test re-arms a timer that `host.arm`
(`js/clock/src/host.ts:44-63`) attributes to the running test, and a sweep
firing during a `Manual`-clock test mixes a host deadline onto the `Manual`
clock.

- **Bind `Clock.sleepUntil` to the captured backend and owner**:
  - In `js/clock/src/host.ts`, extract a package-private
    `hostArm(at, ready, ref, owner?)` mirroring `hostNow(owner?)`, with
    `host.arm` delegating to `hostArm(at, ready, ref, guard.test)`.
  - In `js/clock/src/captured.ts`, add
    `sleepUntil(at: Instant, options?: { signal?: AbortSignal; ref?: boolean }): Promise<void>`
    on `Clock`, wiring `timer.ts`'s `wait` helper to `this.#backend` (and
    `hostArm(..., this.#owner)` when `this.#backend === host`). Update any
    `@moq/clock` API snapshots.
- **Use the captured clock in `Pool`**: capture `Clock.current()` at `Pool`
  construction (`js/net/src/cache.ts`, matching `js/net/src/datagram.ts:77`) and
  use it in both `Pool.now()` (`cache.ts:54-59`) and `Pool.#arm()`
  (`cache.ts:85-99`). Production runs on one ambient host clock so expiry
  behavior is unchanged, and `Manual`-clock tests in `js/net/src/cache.test.ts`
  stay on their captured `Manual` clock across advances.
- **Cover the track's reads in the sweep**: `Pool.sweep()` also reaches ambient
  `now()` in `js/net/src/track.ts` through `#expireDrops`, `#trimDrops`,
  `#forgetDrops`, and `#forgot`, which would still fail the later test and stop
  the sweep before it re-arms. Read the pool's captured clock on every path the
  sweep reaches, and stamp what it compares there from that same clock.
- **Regression test**: add a test under the `@moq/clock` preload (like
  `js/clock/src/guard.test.ts`) where a `hostTime()` test creates a
  short-expiry `Pool` whose idle sweep fires and re-arms during a later guarded
  host-clock test, and also during a later `Manual`-clock test, and verify both
  later tests pass. Keep each later test running until the re-armed sweep also
  fires, since the guard blames a timer's owner only when it fires, and include a
  track holding expiring skips so the sweep reaches the track's reads. Prefer
  placing the `Pool` regression test in `js/net`.

Public API: additive (`Clock.sleepUntil` on `@moq/clock`). Wire: none.

## Closes

- [#13070](https://github.com/moq-dev/moq/issues/13070)
