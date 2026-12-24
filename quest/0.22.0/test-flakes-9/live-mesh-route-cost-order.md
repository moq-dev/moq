# [S] Fix or tighten live mesh route cost ordering in route_failover

## Goal

`route_failover::live_mesh_withdraw_retracts_once_without_latency` passes deterministically across random task schedules, including `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1659169594420703710`, by fixing route selection if a relay replaced a still-standing cheaper path with a costlier one, or correcting the test's update rule if the cheaper path was legitimately withdrawn for an instant.

Non-goals: masking the failure with retries, sleeps, or loose assertions; changing public API or wire format.

## Plan

Imported 2026-12-24 from [moq-dev/moq#13669](https://github.com/moq-dev/moq/issues/13669). Follows `quest/0.22.0/test-flakes-9/README.md` rules.

### Code context

- `rs/moq-net/tests/integration/route_failover.rs:659`: `live_mesh_withdraw_retracts_once_without_latency` announces and withdraws a broadcast across 5 publishers in the 34-relay mesh with `Duration::ZERO` link latency.
- `rs/moq-net/tests/integration/route_failover.rs:682-690`: asserts every `Update` moves onto a strictly cheaper path (`now.cost < was.cost`) or onto a fresh next hop at the same cost (`now.cost == was.cost && fresh`), available throughout.
- Observed failure (1 of 4 full `just rs sweep` runs on a branch from `7e47f86298`): `publisher 22, relay 28: Start cost 2, then Update cost 3, cost 2, cost 1, ...`. See also [moq-dev/moq#12314](https://github.com/moq-dev/moq/pull/12314).

### Approach

1. Reproduce deterministically with `KIO_SIM_SCHEDULE=random KIO_SIM_SEED=1659169594420703710 just rs test -p moq-net --features moq-net/async -E 'test(=route_failover::live_mesh_withdraw_retracts_once_without_latency)'`. If it no longer reproduces on `main`, find the PR that fixed it and delete this quest per `test-flakes-9/README.md`.
2. Trace relay 28's route table and incoming route/claim events for publisher 22 to establish whether the cost-2 route was still standing when relay 28 emitted `Update` cost 3, or whether the cost-2 route was briefly withdrawn before settling on cost 1.
3. If the cheaper route was still standing, fix route selection so a relay never replaces a standing route with a costlier one, and add a focused regression test.
4. If the cheaper route was briefly withdrawn under a valid zero-latency task interleaving, update the rule and comment at `rs/moq-net/tests/integration/route_failover.rs:682-690` to match the real invariant without weakening the withdrawal check.

Public API: none. Wire: none.

## Closes

- [#13669](https://github.com/moq-dev/moq/issues/13669)
