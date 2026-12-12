# [S] Tooling: remeasure tests time out under a loaded just check

## Goal

`sh/gh/remeasure.test.ts` passes reliably under a loaded `just check`, without raising its timeout or adding retries.

## Plan

Found in [moq-dev/moq#11280](https://github.com/moq-dev/moq/pull/11280) on macOS: in a full local `just check` on a host loaded by other agents, `generated PR preserves the resolver report and credits the workflow` and `a failed measurement still uploads its logs and none of its binaries` hit Bun's 5 s per-test timeout (exit code `null` from `Bun.spawnSync` of `sh/gh/remeasure.ts`), and the killed run then raised an unhandled `ENOENT` for `.tmp/remeasure/logs/interop-x/sub.log` between tests. Each test runs `remeasure.ts` as a real process against stub tools on `PATH`.

Reproduce by slowing only the spawned `remeasure.ts` or its stubs, never by loading the host; then make the test independent of process start-up latency (drive `remeasure.ts` in-process, or assert on its completion event rather than a wall-clock budget), and make a killed run leave no error for the next test.

Public API: none. Wire: none.
