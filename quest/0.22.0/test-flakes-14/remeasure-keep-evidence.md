# [S] Eliminate keepEvidence timeout flake in sh/gh/remeasure.test.ts under load

## Goal

Diagnose and eliminate the filesystem or scheduler contention causing
`sh/gh/remeasure.test.ts`'s `keepEvidence` test
(`"kept evidence is the logs and the matrix inputs, not build output"`,
`sh/gh/remeasure.test.ts:16-63`) to exceed Bun's 5 s default timeout under
concurrent `just check` runs on shared hosts, without raising its timeout,
adding retries, or weakening coverage of excluded build output, included
evidence, and the missing-directory case.

## Plan

Observed failure ([#15046](https://github.com/moq-dev/moq/issues/15046)): during
local `quest gate just check` verification for
[#15044](https://github.com/moq-dev/moq/pull/15044) on a shared Linux ARM64 host
(with tooling unchanged from `aaca78d624`), `sh/gh/remeasure.test.ts`'s
`"kept evidence is the logs and the matrix inputs, not build output"` failed at
`11613.59ms` against Bun's 5000 ms default timeout, while running
`quest gate bun test ./sh/gh/remeasure.test.ts` in isolation took 51 ms for all
six tests and 33 ms for this case.

`keepEvidence` (`sh/gh/remeasure.ts:43-55`) is O(N) over 23 tiny files (14 kept,
9 dropped) under `.tmp/remeasure-test-*`, performing synchronous
`readdirSync(..., { recursive: true, withFileTypes: true })`, `mkdirSync`, and
`copyFileSync`. `sh/gh/remeasure.test.ts` creates scratch fixtures inside the
checkout's `.tmp/` (`sh/gh/remeasure.test.ts:17-18`, plus `111-112` and
`148-149`), while `rs/xtask/src/jobs.rs:41-86` fans out `Pool::Test` to
`worker_budget().min(16)` concurrent tooling test processes on the shared
worktree.

Steps:

1. **Instrument and reproduce without loading host CPU** (never run `stress` or
   load host CPUs; slow only the code under test, e.g., pinning with `taskset`
   or running bounded concurrent tooling passes):
   - Capture per-step monotonic timings around fixture creation (`mkdirSync` /
     `writeFileSync`), `keepEvidence`, verification (`readdirSync` /
     `readFileSync`), and `rmSync` cleanup alongside host filesystem, mount,
     and scheduler evidence.
   - Distinguish worktree `.tmp/` disk I/O contention (vs `os.tmpdir()`,
     respecting repository temp-dir rules) from `rs/xtask/src/jobs.rs:41-86`'s
     `worker_budget().min(16)` concurrent `bun test` fan-out starving individual
     test processes under shared-host gates, or any Bun-specific `readdirSync` /
     filesystem bottleneck inside `keepEvidence`.

2. **Fix the verified root cause**:
   - Keep the test's 5 s default timeout, add no retries, and preserve full
     coverage of excluded build output, `node_modules` exclusion, included
     evidence, and the missing-directory case.
   - If worktree `.tmp/` I/O contention causes the stall, move test scratch
     directories off the shared worktree `.tmp/` to an isolated temp directory
     (e.g., `os.tmpdir()`, respecting repository temp-dir rules and cleaning up
     in `finally`) across `sh/gh/remeasure.test.ts`.
   - If `rs/xtask/src/jobs.rs:41-86`'s concurrent `Pool::Test` fan-out starves
     `bun test` processes under shared-host gates, bound or schedule the
     tooling test pool cleanly without breaking `QUEST_WORKERS` or
     `CHECK_TOOLING_JOBS`.
   - If `keepEvidence` itself performs avoidable syscalls or hits a Bun
     filesystem quirk, fix it directly and add a regression check if warranted.

3. **Verify**:
   - Confirm the reproducing setup stays well below Bun's 5 s default timeout
     across repeated runs without raising timeouts or adding retries.
   - Run `just check` and `just gh test`.

Public API: none. Wire: none.

## Closes

- [#15046](https://github.com/moq-dev/moq/issues/15046)
