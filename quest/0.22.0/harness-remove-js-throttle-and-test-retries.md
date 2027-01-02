# [S] Remove load-average throttling from JS test scheduling

## Goal

Run Bun test shards up to the shared worker budget without reducing concurrency based on CPU count divided by two or host load. Preserve cross-process worker and descriptor admission in `SlotPool`, including safety under macOS's 256-descriptor limit.

## Plan

[The readiness changes](https://github.com/moq-dev/moq/pull/15295) removed interop reloads and test polling. The remaining change depends on [the slow Bun tests](https://github.com/moq-dev/moq/pull/15289). With the throttle still in place on `3ca1578cee0` plus the readiness changes, `just js test` passed in 31.05 s on a 24-CPU Linux host (one-minute load 13.20 at entry). A separate run of the 26 delayed-audio tests started at load 21.71 and took 13.45 s. Its slowest case was the 100 ms switch back to the primary at 1.215 s. This single run does not establish worst-case headroom for the full suite.

After the dependency lands, measure individual test durations and wall time across repeated `just js test` runs on a busy host. Only remove the half-CPU and load-average scaling in `sh/js/workspace.py` when all tests stay well under Bun's 5 s deadline. Keep worker and descriptor coverage, update the scheduling tests, and compare the same runs before and after. Run `just gh test` and `just ci`. Keep timeouts and assertions intact and add no retries.

Public API and wire stay unchanged.

## Waiting

- moq-dev/moq: [#15289](https://github.com/moq-dev/moq/pull/15289) has merged into main.
