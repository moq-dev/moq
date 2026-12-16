# [S] Arm recency sampling on pool resize and synchronize eviction boundary tests

## Goal

Poll and wake recency sampling when a pool becomes bounded and synchronize on actual eviction before asserting the gap, so both `drop_record::relay_pool_pressure_folds_every_reported_run` and `publisher_accounting::evicted_groups_without_a_handler_are_not_found` pass under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Failing cases under `KIO_SIM_PROBE=1` (`random` seed 1):
- `drop_record::relay_pool_pressure_folds_every_reported_run` (`rs/moq-net/tests/integration/drop_record.rs:573`): the parked origin arms its recency timer only on a probe poll after `pool.resize(4 * 1024)`.
- `publisher_accounting::evicted_groups_without_a_handler_are_not_found` (`rs/moq-net/tests/integration/publisher_accounting.rs:708`): group 3 can still arrive in the cold zero-link case before reclamation completes.

Steps:
- Check the cache pool and origin driver contract on `resize`, ensuring enabling a bound wakes/polls the driver so recency sampling arms immediately (and cover registration vs resize order).
- Trace reclamation vs reader creation in `evicted_groups_without_a_handler_are_not_found` and synchronize on actual eviction before asserting the declared `0..4` gap.
- Note that open [PR #11882](https://github.com/moq-dev/moq/pull/11882) (`publisher-skip-boundary.md`) also edits `drop_record.rs` and `publisher_accounting.rs`.
- Verify both cases pass under `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [Retain a publisher's skip boundary past cache eviction (Rust and JS)](/quest/0.22.0/publisher-skip-boundary.md) - open PR #11882 edits both `drop_record.rs` and `publisher_accounting.rs`

## Closes

- [#12051](https://github.com/moq-dev/moq/issues/12051)
