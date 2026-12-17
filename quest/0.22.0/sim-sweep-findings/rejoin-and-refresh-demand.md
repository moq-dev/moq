# [S] Propagate fresh demand across cancellation and multi-hop relay refresh

## Goal

Propagate fresh demand across cancellation acknowledgement and multi-hop relay refresh while preserving refresh's cache-first contract, so `rejoin::rejoin_during_the_cancel_skips_the_cache` and `refresh::json_snapshot_refresh_crosses_a_two_relay_cluster` pass under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Failing cases under `KIO_SIM_PROBE=1`:
- `moq-net` `rejoin::rejoin_during_the_cancel_skips_the_cache` (`rs/moq-net/tests/integration/rejoin.rs:359`, `random` seed `4324660931081813869`): serves stale `lite-01` cached group first when rejoining while cancel is in flight.
- `moq-net-tests` `refresh::json_snapshot_refresh_crosses_a_two_relay_cluster` (`rs/moq-net-tests/tests/integration/refresh.rs:20`, `random` seed 1): producer refresh and two reads fail to complete across the two-relay cluster.

Steps:
- Trace demand edits and cancellation acknowledgement hop by hop in both cases to identify the first hop dropping fresh demand.
- Fix the demand propagation race while keeping refresh's distinct cache-first contract (existing readers keep deltas; a late reader receives the cached group and then a fresh complete snapshot).
- Verify both tests pass under `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Closes

- [#12053](https://github.com/moq-dev/moq/issues/12053)
