# [M] Fail the Bun test that leaks a console spy or host timer

## Goal

After a test's own teardown, the shared clock preload fails that test for
each unrestored `console.*` spy or active host timeout or interval, reports
where it was created, and restores globals and cancels timers before another
test can inherit them. Timers on a discarded `Manual` clock are out of scope.

## Plan

1. **Verify Bun's hook order first** in a child `bun test` with the real
   preload, a second cleanup preload and a file-level `afterEach`. Check FIFO
   versus LIFO within and across scopes. There are 139 `spyOn(console, ...)`
   calls under `js/` on the planning base. Files such as
   `js/net/src/connection/reload.test.ts` rely on
   `afterEach(() => mock.restore())`.

   In a Bun 1.4.5 probe, preload hooks registered first, but suite and file
   teardown ran first. Preload `afterEach` hooks then ran FIFO, so the clock
   hook precedes `js/net/src/cache.test-util.ts` in both net and watch.
   `onTestFinished` callbacks ran FIFO after all of them. Register the final
   check from the clock preload's **afterEach** via `onTestFinished`, so
   existing test callbacks, file restores and cache sweep cancellation have
   run and Bun still attributes the failure to the owner. Pin that behavior
   in the fixture before enabling the guard.
2. In `js/clock/src/preload.ts`, record creations against the current
   `guard.test` with an eager stack. Capture Bun's original `spyOn` before
   wrapping just that export with `mock.module("bun:test", ...)`. A two-file
   Bun 1.4.5 probe intercepted named imports even after `mock.restore()`.
   Delegate every call, recording the original console method and returned spy on
   first installation. Only report spies still installed at teardown.
   Preserve `using`, `mockRestore()`, `mock.restore()` and non-console mocks.
3. Track live global `setTimeout` and `setInterval` handles and their clears
   in the preload. Preserve callback arguments and native handles, including
   `unref()`. Retire one-shots on fire and intervals only on cancellation.
   Count each live `host.arm` in `js/clock/src/host.ts` once.
   Enforce timer cleanup even after `hostTime()`. Keep the original stack
   across internal timeout reschedules. Disarm and synchronous
   completion must leave no record. Leave process setup outside test ownership
   and never retain or inspect `Manual` instances or depend on garbage collection.
4. Preserve the existing host-read and timer-fire failures. Collect all
   leaks, restore each leaked spy and cancel each outstanding handle even on
   failure, then report the creator stacks together. Clear ownership and
   reset the ambient clock. Make cleanup idempotent and clear stale state
   before the next test if a timeout or throwing teardown skipped the final
   callback. Never charge a later test for an earlier leak.
5. Extend the subprocess and JUnit cases in `js/clock/src/guard.test.ts`.
   Replace the passing leaked timer and the next test waiting for it with
   an owner failure and a clean follower. Add failures for a leaked
   `console.debug` spy, raw timeout, interval and live `host.arm`, including
   combined leaks and a test that throws. Repeat the timer leak cases after
   `hostTime()` and require the same failures. Check source locations, restored
   methods, empty call history and cancellation without waiting out a delay.
   Pass explicit and file-level restores, test-finish cleanup, stopped
   intervals, fired or cleared timeouts, disarmed timers and a discarded
   manual clock with pending work. Exercise two files in the same process.
6. Keep the preload coverage check in `js/common/deps.ts`. Run
   `just js fast clock guard.test.ts`, the full sharded `just js test` and
   `just ci`. Fix every newly exposed leak at its owner in the same PR
   across all guarded workspaces (16 `js/*/bunfig.toml` files load the
   preload on the planning base). Keep the guard test-only, with no new
   public API or exemptions.

## Closes

- [#14514](https://github.com/moq-dev/moq/issues/14514)
