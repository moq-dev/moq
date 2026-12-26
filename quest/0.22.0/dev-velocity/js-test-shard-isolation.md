# [M] Isolate @moq/net and @moq/watch test state for Bun sharding

## Goal

`@moq/net` and `@moq/watch` run deterministically under `sh/js/workspace.py`'s
multi-worker `bun test` file sharding (removing both packages from
`UNSAFE_SHARD`) without intermittent session closes, remote-stream errors, or
missing-mock failures, while keeping every test running exactly once with
unchanged assertions and timeouts. In addition, a timed-out `@moq/hang` test
leaves nothing running that can fail the next test, and `@moq/hang` shards pass
alongside the full workspace.

Non-goals: raising Bun's 5 s timeout, retrying flaky tests, weakening
assertions, cutting the CPU cost of the five slow tests tracked in
`/quest/0.22.0/test-flakes-10/js-net-watch-test-cost.md`, or changing public
APIs or wire formats.

## Plan

Imported 2026-12-25 from [#14045](https://github.com/moq-dev/moq/issues/14045)
and [#14225](https://github.com/moq-dev/moq/issues/14225).
Follows the maintainer decision on
[#13966](https://github.com/moq-dev/moq/pull/13966#issuecomment-8072330202) to
land `sh/js/workspace.py`'s test sharding with `@moq/net` and `@moq/watch`
excluded in `UNSAFE_SHARD` first and isolate them here.

### Premise check and likely causes

Each shard in `sh/js/workspace.py` runs in its own `bun test` subprocess, and
`js/net/src/mock.ts` holds no module-level shared simulated relay
(`WRITABLE_STRATEGY` and `READABLE_STRATEGY` at `js/net/src/mock.ts:73-74` are
immutable constants, and `MockTransport` pairs are created per test). Separate
shards therefore cannot share in-memory JS relay state. Two likelier causes must
be distinguished before changing fixtures:

1. **Within-shard file-order and leaked module state**: round-robin sharding
   (`files[index::workers]`) changes which `*.test.ts` files share a `bun test`
   process and in what order. Process-wide singletons and globals to audit:
   - `js/clock/src/ambient.ts:4`: `let current` ambient clock stack (an unclosed
     `install()` or dangling timer leaks into subsequent files in the same
     process).
   - `js/net/src/connection/ticker.ts:9-10`: page-wide `subscribers` set and
     `running` `AbortController` loop sleeping on `now()`/`sleepUntil` while any
     subscriber remains registered.
   - `js/net/src/connection/pool.ts:44,651`: process-wide `pool` `Map` with
     `LINGER = Duration.millis(2000)` keeping unreferenced pooled connections
     alive across test boundaries.
   - `js/watch/src/` `mock.module(...)` and `globalThis` mutations (for example,
     `js/watch/src/seek.test.ts:13,28,65-90` mutating `globalThis.document` and
     `globalThis.VideoDecoder` and mocking `./text/captions.ts`; multiple
     `js/watch` test files locally mocking `./audio/render-worklet.ts?worklet`).
2. **Parallel CPU contention**: running up to `min(8, nproc, len(files))`
   parallel `bun test` workers (`workers` at `sh/js/workspace.py:357`, sharing
   the `slots` semaphore at `sh/js/workspace.py:327` with other workspace
   packages) can starve wall-clock or simulated-clock tests into timeouts or
   race conditions. In [#14225](https://github.com/moq-dev/moq/issues/14225),
   both timed-out `@moq/hang` tests
   (`js/hang/src/container/consumer.ordered.test.ts:166`, ~51 ms normally, and
   `js/hang/src/container/live-join.test.ts:96`, ~262 ms normally after
   [#14127](https://github.com/moq-dev/moq/pull/14127) split
   [#14132](https://github.com/moq-dev/moq/issues/14132)) run in separate
   shards (5 and 6 of 8) and still hit Bun's 5 s limit under host load,
   pointing to host-wide contention rather than per-test CPU cost alone.

### Implementation

1. **Reproduce sequentially first, then in parallel**:
   - Using `sh/js/workspace.py`'s deterministic `files[index::workers]`
     partition, run each shard **sequentially** (one shard process at a time)
     for `@moq/net` (177 `*.test.ts` files) and `@moq/watch` (66 `*.test.ts`
     files) and compare against an unsplit `bun test` run. Failures here isolate
     within-shard file-order or leaked-module-state coupling.
   - Next, run the shards **in parallel**, both standalone and alongside the
     other workspace packages (including `@moq/hang`'s 8 shards), without
     raising Bun's 5 s timeout or synthetically loading the host. Failures that
     appear only in parallel runs isolate CPU/scheduling contention or
     host-clock races.
2. **Isolate leaked state and teardown**:
   - In `js/hang/src/container/live-join.test.ts`, move `sweep()`'s connection
     cleanup (`js/hang/src/container/live-join.test.ts:88-89`, closing
     `cleanup` entries and `origin`) into `onTestFinished`, stop the frame loop
     (`js/hang/src/container/live-join.test.ts:78-87`) via an abort flag or
     signal set in `onTestFinished`, close `clock`
     (`js/hang/src/container/live-join.test.ts:36`) there so the `Manual` clock
     does not remain installed, and register each viewer's cleanup before its
     first `await` (`js/hang/src/container/live-join.test.ts:54-64`) so a
     timed-out half leaves no in-progress `join()` running to fail the next
     test with `remote error: 48`.
   - Fix each reproduced leak at its source so ambient clocks
     (`js/clock/src/ambient.ts`), ticker subscriptions
     (`js/net/src/connection/ticker.ts`), pooled connections
     (`js/net/src/connection/pool.ts`), `mock.module` hooks, and `globalThis`
     stubs (`js/watch/src/fixture.test-util.ts`,
     `js/watch/src/ui/dom.test-util.ts`, `js/watch/src/seek.test.ts`, etc.) are
     scoped per test and cleanly torn down even on early exit or timeout.
   - Ensure every test file sets up any DOM or module mocks it needs rather than
     relying on a sibling file in the same Bun process.
   - Replace any host-clock wait exposed by parallel execution with `@moq/clock`
     `Manual` or an explicit event await instead of raising timeouts.
3. **Bound shard concurrency and remove sharding exclusions**:
   - Check whether running up to 8 shards per package under `slots`
     (`sh/js/workspace.py:327`) and `workers` (`sh/js/workspace.py:357`)
     oversubscribes a busy host when `@moq/hang`, `@moq/net`, and `@moq/watch`
     run alongside the rest of the workspace; cap concurrent shard workers in
     `sh/js/workspace.py` (or cut redundant work in
     `js/hang/src/container/consumer.ordered.test.ts:166` and
     `js/hang/src/container/live-join.test.ts:96`) so mocked-clock tests stay
     well under Bun's 5 s limit even when constrained (for example, pinned to
     fewer cores with `taskset` rather than synthetically loading the host).
   - Remove `@moq/net` and `@moq/watch` from `UNSAFE_SHARD` in
     `sh/js/workspace.py` (deleting `UNSAFE_SHARD` if empty) and update
     `sh/js/workspace.test.py`.
   - Note overlap with [#14161](https://github.com/moq-dev/moq/pull/14161) in
     `sh/js/workspace.py` if sharding changes (such as `slots` or `workers` at
     `sh/js/workspace.py:327,357`).
4. **Validation**:
   - Confirm total executed test counts under sharded runs match unsplit
     `bun test` runs for both `@moq/net` and `@moq/watch` (every test runs
     exactly once, with unchanged assertions and timeouts).
   - Run `@moq/net`, `@moq/watch`, and `@moq/hang` sharded both standalone and
     alongside the full JS workspace, measuring before/after wall-clock time
     via `quest gate` and recording observed numbers in the PR body (per
     `/quest/0.22.0/dev-velocity/README.md`).
   - Run `python3 sh/js/workspace.test.py`, `just gh test`, and `just ci`.

Public API: none. Wire: none.

## Closes

- [#14045](https://github.com/moq-dev/moq/issues/14045)
- [#14225](https://github.com/moq-dev/moq/issues/14225)

## Related

- [/quest/0.22.0/test-flakes-10/js-net-watch-test-cost.md](/quest/0.22.0/test-flakes-10/js-net-watch-test-cost.md) - cuts CPU cost of five slow `@moq/net` and `@moq/watch` tests ([#14011](https://github.com/moq-dev/moq/issues/14011))
- [/quest/0.22.0/dev-velocity/shard-net-mux-tests.md](/quest/0.22.0/dev-velocity/shard-net-mux-tests.md) - parallel test sharding on the Rust side
