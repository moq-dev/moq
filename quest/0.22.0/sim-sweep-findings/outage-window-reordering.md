# [M] Preserve the outage recovery window under adversarial task reordering

## Goal

Trace front switch, retained history, backfill, and fixture acquisition so all three `route_change` and `route_health` outage recovery cases preserve exact frame order within budget under random and PCT schedules with `KIO_SIM_PROBE=1`.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). Failing cases under `KIO_SIM_PROBE=1`:
- `moq-net` `route_change::resume_delivers_an_outage_within_the_budget` (`rs/moq-net/tests/integration/route_change.rs:908`, `random` seed 1): loses groups 5-9.
- `moq-net` `route_change::resume_delivers_the_outage_tail_within_the_budget` (`rs/moq-net/tests/integration/route_change.rs:919`, `random` seed 1): loses groups 6-9.
- `moq-net` `route_health::a_standby_recovers_a_payload_stall_within_its_budget` (`rs/moq-net/tests/integration/route_health.rs:544`, `pct` seed `11295857045241632915`): loses group 3 frame 0 on the upstream stall path.

Steps:
- Trace front switch time, retained history, demand, and backfill through the first missing key in each case.
- Check first whether the fixture triggers the outage before actually acquiring the old front, before altering production resume logic.
- Preserve exact frame order and budget assertions, verify all three cases under `random` and `pct` with `KIO_SIM_PROBE=1`, and run the `verify-resume` and `verify-failover` TLA+ suites if any model or production resume/failover code changes.

Public API: none. Wire: none.

## Closes

- [#12054](https://github.com/moq-dev/moq/issues/12054)
