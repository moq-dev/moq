# [S] Bound JS test shard concurrency across packages and host load

## Goal

`just ci`'s `js_test` lane bounds concurrent Bun test shards across packages and host load so unaffected JS tests stay well under Bun's 5 s per-test limit on a busy shared host without raising timeouts or adding retries.

## Plan

On a busy 64-core shared host (load 30–100), 4 of 5 `just ci` runs on [moq-dev/moq#14647](https://github.com/moq-dev/moq/pull/14647) (which touched no JS) failed in `js_test` because unrelated tests in `@moq/net`, `@moq/hang`, and `@moq/watch` hit Bun's 5 s per-test timeout; the 5th run (started at load 39) passed, and the timed-out tests pass in ~0.2 s outside the gate even at load > 50.

Prior work ([moq-dev/moq#14225](https://github.com/moq-dev/moq/issues/14225), [moq-dev/moq#14228](https://github.com/moq-dev/moq/pull/14228), [moq-dev/moq#14234](https://github.com/moq-dev/moq/pull/14234)) isolated and sharded large JS suites while deliberately keeping Bun's 5 s limit as a starvation signal, but multi-package and multi-lane oversubscription remains:

- `sh/js/workspace.py:184-192`: `shard_count(files)` returns `max(1, min(8, (os.cpu_count() or 1) // 2, files))` from static CPU count alone, with no `os.getloadavg()` awareness.
- `sh/js/workspace.py:331`: `slots = threading.BoundedSemaphore(os.cpu_count() or 1)` is per-process and not shared across concurrent `workspace.py` invocations (unlike `dist_lock` and `site_lock`).
- `sh/js/workspace.py:352-388`: `test_script()` fans out `shard_count(len(files))` Bun shard processes whenever a package has `len(files) >= 16`.
- `sh/dispatch.sh:97-100`, `sh/dispatch.d/js.sh:24-31,85`, `quest.toml:106-159`, `sh/local.sh:1-18`: on `>= 64`-core hosts `CHECK_JOBS=6` and `CHECK_PARALLEL_RUST=1` run `js` (`lane=js_dist`), `js_test` (`lane=js_test`, invoking `python3 sh/js/workspace.py test --units $QUEST_UNITS` per unit via `quest test`), and Rust lanes concurrently after a single `sh/local.sh` gate admission.

Constraints (following [test-flakes-10](/quest/0.22.0/test-flakes-10/README.md) and the `#14225`/`#14234` decision):

- Do **not** raise Bun's 5 s per-test timeout or add retries/sleeps.
- Do **not** load the host CPU to reproduce.

Approach:

1. **Measure the `just ci` JS gate topology first**: record concurrent `workspace.py` processes, active Bun shard count, host load average, and per-test wall time alongside `check js` and Rust lane overlap so the concurrency bound is grounded in measurement rather than guessed.
2. **Make JS test concurrency cross-process and load-aware**: bound concurrent Bun test shards across `workspace.py` invocations and scale `shard_count` / shard admission with host load in `sh/js/workspace.py` (and coordinate `js_test` vs `js` in `sh/dispatch.d/js.sh` if measurement shows `js-check` contention is a primary factor), without regressing idle-host wall time needlessly.
3. **Preserve failure signaling**: keep Bun's 5 s per-test timeout and no-retry invariant intact.
4. **Verify deterministically**: extend `sh/js/workspace.test.py` (alongside the existing `shard_count` tests at `sh/js/workspace.test.py:372-389`) with deterministic unit tests mocking `os.getloadavg()` and `os.cpu_count()` plus cross-process concurrency bounds, and verify `just check` and `just ci` pass cleanly.

Public API: none. Wire: none.

## Closes

- [#14672](https://github.com/moq-dev/moq/issues/14672)
