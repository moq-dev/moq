# [M] Reconcile QUIC driver timers before parking under adversarial schedules

## Goal

Reconcile `State::drive_timer` (`rs/moq-tokio/src/quic/driver/connection.rs:939-970`) after any `poll_timeout()` mutation before parking so all six named `moq-tokio` (`sim`, `failover`) and `moq-relay` (`quic_sim`) cases pass under random and PCT schedules with `KIO_SIM_PROBE=1` and preserve deterministic replay traces.

## Plan

Found by [moq-dev/moq#11648](https://github.com/moq-dev/moq/pull/11648). A `KIO_SIM_PROBE=1` backtrace reaches `moq_tokio::quic::driver::connection::State::drive_timer` (`rs/moq-tokio/src/quic/driver/connection.rs:939-970`) on a parked poll because packet generation or application writes mutate `inner.poll_timeout()` after the timer was polled without reconciling the armed deadline or waking the driver.

Affected tests (verify all under both `random` and `pct` with `KIO_SIM_PROBE=1`):
- `moq-tokio` `sim::congested` (`rs/moq-tokio/tests/integration/sim.rs:48`, internal seeds)
- `moq-tokio` `sim::replays` (`rs/moq-tokio/tests/integration/sim.rs:68`, internal seeds; confirm identical delivery and drop traces on replay)
- `moq-tokio` `failover::losing_the_primary_hands_over_the_backup` (`rs/moq-tokio/tests/integration/failover.rs:54`, `random` seed 1)
- `moq-relay` `quic_sim::a_group_carries_a_bulk_transfer_losslessly` (`rs/moq-relay/tests/integration/quic_sim.rs:437`, `random` seed 1)
- `moq-relay` `quic_sim::concurrent_groups_carry_bulk_transfers_losslessly` (`rs/moq-relay/tests/integration/quic_sim.rs:445`, `random` seed `1787614217043490042`)
- `moq-relay` `quic_sim::a_reader_behind_a_warmed_relay_starts_at_the_first_group` (`rs/moq-relay/tests/integration/quic_sim.rs:82`, `pct` seed `5266870990127847832`)

Steps:
- Trace every mutation in the connection driver poll loop (`connection.rs`) that can change `self.inner.poll_timeout()` (transmit, inbound packet handling, application stream/datagram writes), and reconcile `drive_timer` before parking so the armed `kio::clock::Sleep` always matches `poll_timeout()`.
- Note that open PRs [PR #11789](https://github.com/moq-dev/moq/pull/11789), [PR #11540](https://github.com/moq-dev/moq/pull/11540), and [PR #11892](https://github.com/moq-dev/moq/pull/11892) also edit `rs/moq-tokio/src/quic/driver/connection.rs`; coordinate conflicts cleanly on merge.
- Confirm identical delivery and drop traces in `sim::replays` and add a focused regression test for post-write timer updates.

Public API: none. Wire: none.

## Closes

- [#12052](https://github.com/moq-dev/moq/issues/12052)
