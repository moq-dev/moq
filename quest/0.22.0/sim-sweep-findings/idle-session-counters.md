# [S] Measure idle driver work with an instrumented waker under KIO_SIM_PROBE

## Goal

Measure wake-driven work in `idle_session` with an instrumented waker and bracket sampling ticks so `KIO_SIM_PROBE=1` probe polls never distort counters while an extra periodic wake still fails the test.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Under `KIO_SIM_PROBE=1` (`random` seed 1), three tests in `rs/moq-net/tests/integration/idle_session.rs` fail because probe polls directly inflate raw poll/read counters or land on tied deadlines:
- `idle_viewer_does_not_wake_the_server` (`idle_session.rs:66`): counts 9 stats reads in 60 s.
- `ietf_stats_refresh_costs_one_driver_poll` (`idle_session.rs:114`): sees 99 of 100 samples at a tied deadline.
- `wire_collection_never_arms_the_idle_sampler` (`idle_session.rs:317`): counts 63 polls instead of 0/3.

Steps:
- Measure wake-driven work with an instrumented waker and bracket the sampling interval between ticks rather than counting raw probe polls or exempting the tests from `KIO_SIM_PROBE=1`.
- Verify the instrumented waker check catches a broken variant that adds a spurious periodic wake (without committing the scratch mutation).
- Verify all three tests pass under both `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Closes

- [#12048](https://github.com/moq-dev/moq/issues/12048)
