# [M] Wake parked lite-06 route drivers and eliminate duplicate mesh claim updates

## Goal

Wake every parked lite-06 route driver and eliminate redundant route `Update` publications so `mesh_sweep::seeded_meshes_hold_the_route_rules::lite06`, `route_failover::live_mesh_withdraw_retracts_once_without_latency`, and `route_audit::domains::a_ring_of_meshes_carries_a_claim_and_its_end_without_circling` pass under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Failing cases under `KIO_SIM_PROBE=1`:
- `mesh_sweep::seeded_meshes_hold_the_route_rules::lite06` (`rs/moq-net/tests/integration/mesh_sweep.rs:801`, default route seeds): parked lite-06 route driver hits a probe event.
- `route_failover::live_mesh_withdraw_retracts_once_without_latency` (`rs/moq-net/tests/integration/route_failover.rs:552`, `random` seed 1): extra `Update` follows `Start`.
- `route_audit::domains::a_ring_of_meshes_carries_a_claim_and_its_end_without_circling` (`rs/moq-net/tests/integration/route_audit/domains.rs:85`, `pct` seed `18356804987010547433`): extra `Update` before R2 end.

Steps:
- Trace the lite-06 route driver at the first probe event to fix the missed wake / parked progress.
- Record the source and identity of each extra `Update` in `route_failover` and `route_audit`, separate setup convergence from withdrawal using observed route events, and eliminate redundant `Update` publications at their source.
- Verify all three suites pass under `random` and `pct` schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Closes

- [#12055](https://github.com/moq-dev/moq/issues/12055)
