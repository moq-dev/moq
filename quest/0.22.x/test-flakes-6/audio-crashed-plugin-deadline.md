# [S] Report crashed moq-audio plugin host as exited instead of missed deadline

## Goal

`moq-audio` reports a crashed plugin host as an exited host rather than a missed 20 ms deadline under CPU contention, so `filter::plugin::tests::a_crashed_plugin_is_bypassed_and_reported` passes reliably under a loaded `just check` without raising timeouts or adding retries.

Non-goals: raising the 20 ms plugin deadline, loosening `a_hung_plugin_is_bypassed_and_reported`, or adding test retries.

## Plan

Culprit PR: [moq-dev/moq#11026](https://github.com/moq-dev/moq/pull/11026) (`518f6fdd6b`, `feat(audio): per-source filter chain with out-of-process CLAP and VST3 plugins`). Auto-planned into `0.22.x/test-flakes-6/` per [quest/README.md](/quest/README.md) (local/merge-queue flake hit during PR `#11208`'s `just check`).

- **Verified root cause (`rs/moq-audio/src/filter/plugin.rs:39,58-59,233-249,282-311,482-498`)**: `a_crashed_plugin_is_bypassed_and_reported` (`rs/moq-audio/src/filter/plugin/tests.rs:226-242`) runs `dev.moq.test.crash` (`std::process::abort()` on first `process()`) and feeds 20 blocks of 10 ms real-time sleeps under `kio::clock::host_time()`, asserting `Status::Failed(msg)` contains `"exited"`. After 2 latency blocks + 5 missed blocks (~70 ms wall time), `PluginStage::score(false)` calls `self.fail("the plugin kept missing its 20 ms deadline")`, which `Link::report` latches forever. Under CPU contention or slow `SIGABRT`/coredump teardown, 70 ms passes before the reader thread sees stdout EOF and reports `"the plugin host exited"`, because `PluginStage::score` never checks `child.try_wait()`.
- Check child exit status (`try_wait()` or equivalent exit-status probe) before reporting a deadline miss in `PluginStage::score` (or when latching failure) so an already-exited host is always reported as exited, even if EOF has not been processed by the reader thread yet.
- Eliminate the wall-time race in `a_crashed_plugin_is_bypassed_and_reported`: because CPU contention can delay the child's abort/teardown enough that `try_wait()` still returns `None` while feeding 20 blocks, submit one block (triggering `dev.moq.test.crash`'s abort) and await the crash/exit event before feeding additional blocks, instead of racing a 20-block `feed()` loop against child teardown. Reproduce the flake first by slowing child teardown or pinning to one core (`taskset`).
- Keep deadline detection covered by the separate `a_hung_plugin_is_bypassed_and_reported` test and verify it still fails with `"deadline"` (a genuinely hung live child must still trip the deadline miss).

Public API: none. Wire: none.

## Closes

- [#11218](https://github.com/moq-dev/moq/issues/11218)
