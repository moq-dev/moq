# [XS] Delete stale seeded bulk-transfer test in quic_sim

## Goal

Delete `concurrent_groups_carry_bulk_transfers_losslessly_seeded` in `rs/moq-relay/tests/integration/quic_sim.rs` while keeping `memory::run_seeded` in `rs/moq-relay/tests/integration/memory.rs` for its active caller in `rs/moq-relay/tests/integration/federation/churn.rs`.

Non-goals: modifying the unseeded `concurrent_groups_carry_bulk_transfers_losslessly` test, deleting `memory::run_seeded`, or changing `moq-net`'s wakeup tests.

## Plan

Decided 2026-12-22 (afk, /quest-afk): ✅ delete `concurrent_groups_carry_bulk_transfers_losslessly_seeded` from `rs/moq-relay/tests/integration/quic_sim.rs` while keeping `memory::run_seeded` in `rs/moq-relay/tests/integration/memory.rs` (still called by `rs/moq-relay/tests/integration/federation/churn.rs`) (rejected: keeping the stale ~34 G-instruction duplicate test; deleting `memory::run_seeded`).

`concurrent_groups_carry_bulk_transfers_losslessly_seeded` (`rs/moq-relay/tests/integration/quic_sim.rs:465`) was pinned for the lost wakeup fixed in [moq-dev/moq#12581](https://github.com/moq-dev/moq/pull/12581), but `bulk` (`rs/moq-relay/tests/integration/quic_sim.rs:515`) writes one group per track and never finishes a track, so it cannot reach that wakeup path. `moq-net`'s own tests (including `fetch_cancel::abandoned_fetch_reaches_the_publisher_lite07`) already cover the wakeup, and the unseeded twin (`concurrent_groups_carry_bulk_transfers_losslessly`, `rs/moq-relay/tests/integration/quic_sim.rs:458`) already runs the same transfer on fresh seeds. Removing the duplicate saves about 34 G instructions per probed schedule in gates and sweeps.

Steps:

1. Once [moq-dev/moq#13028](https://github.com/moq-dev/moq/pull/13028) merges, delete `concurrent_groups_carry_bulk_transfers_losslessly_seeded` and its doc comment in `rs/moq-relay/tests/integration/quic_sim.rs:462-470`.
2. Leave `memory::run_seeded` (`rs/moq-relay/tests/integration/memory.rs:196`) intact; `readers_resume_after_extended_backoff` (`rs/moq-relay/tests/integration/federation/churn.rs:480`) still uses it.
3. Run `just check` and the `moq-relay` `quic_sim` integration tests to confirm the suite passes cleanly.

Public API: none. Wire: none.

## Waiting

- moq-dev/moq: https://github.com/moq-dev/moq/pull/13028 to merge (edits the comment on `concurrent_groups_carry_bulk_transfers_losslessly_seeded` in `rs/moq-relay/tests/integration/quic_sim.rs`)

## Closes

- [#13027](https://github.com/moq-dev/moq/issues/13027)
