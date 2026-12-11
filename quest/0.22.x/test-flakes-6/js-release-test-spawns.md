# [S] @moq/common: release tests hang past bun test's 5 s timeout under load

## Goal

`js/common/release.test.ts` passes reliably under a loaded `just check`, without raising its timeout or adding retries, so `sh/js/workspace.py` can run local package test suites side by side as it already runs checks and builds (it keeps them one at a time until then).

## Plan

Found in [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280) on macOS: during a `sh/js/workspace.py test --all` on a host already loaded by other agents (load average above 15 on 10 CPUs), 8 of its 20 tests failed at Bun's 5 s per-test timeout, each child printing `📦 Building @moq/fixture@1.0.0...` and then nothing until `bun test` killed it as a dangling process (exit code `null`). The same file passes alone in about 8 s of wall time with under 1 s of CPU, and the next `test --all` passed; a later `just ci` failed 6 of its tests the same way. That PR therefore keeps local package tests one at a time; running them side by side cut a `@moq/net` edit's tests from about 20 s to 11 s.

Every test runs the real `release.ts` in a fresh `bun --preload release-clock.ts` process, which in turn starts a stub `bun` and several stub `npm` processes (each another Bun process), all through `Bun.spawnSync`. Reproduce by slowing only that chain (for example by delaying each stub's start), not by loading the host, then find whether the hang is process start-up latency or a stall in `release-clock.ts`'s `for (;;) await clock.fire()` loop, and fix it at that cause: run `release.ts` in-process on the manual clock, or answer the stubs without a process each.

Public API: none. Wire: none.
