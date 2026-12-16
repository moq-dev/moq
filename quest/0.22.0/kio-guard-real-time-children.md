# [XS] Strip preload env vars for kio host-timer guard child tests

## Goal

Make the five deliberate host-timer guard child tests in `rs/kio/src/clock/runtime.rs` (`a_wait_on_the_host_clock_exits`, `a_real_interval_exits`, `a_resumed_runtime_exits`, `a_wait_in_a_spawned_task_exits`, `an_allowed_wait_passes`) pass under deterministic preload test runners (`vango test`, `swole test`) without weakening guard assertions or opting the rest of `kio` into `--real-time`.

## Plan

- Decision: ✅ Strip `LD_PRELOAD` and `DYLD_INSERT_LIBRARIES` only on the 5 deliberate host-timer child spawns in `rs/kio/src/clock/runtime.rs`, verified live under `vango test` on Linux and macOS once [kixel-ai/rust2#1850](https://github.com/kixel-ai/rust2/pull/1850) merges (rejected: landing unverified before `kixel-ai/rust2#1850` merges; adding a runner-specific opt-out env var in `vango`/`swole` that couples standalone `kio` to private runner names).
- Keep the other 13 guard tests in `rs/kio/src/clock/runtime.rs` and all other `kio` tests under the inherited preload.
- Add a unit test covering the child `Command` env-stripping helper so the behavior is checked without needing a preload runner.
- Verify live with `vango test --no-cache -p kio` on both Linux and macOS after [kixel-ai/rust2#1850](https://github.com/kixel-ai/rust2/pull/1850) merges.

## Waiting

- kixel-ai/rust2: Wait for [kixel-ai/rust2#1850](https://github.com/kixel-ai/rust2/pull/1850) to merge (check via `gh pr view 1850 -R kixel-ai/rust2 --json state`) so the fix can be verified live under `vango test --no-cache -p kio` on Linux and macOS.

## Closes

- [#11968](https://github.com/moq-dev/moq/issues/11968)
