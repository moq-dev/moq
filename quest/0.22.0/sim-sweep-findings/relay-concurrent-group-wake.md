# [S] Wake concurrent relay group publishers

## Goal

Ensure concurrent relay group publishers do not lose a wakeup while carrying bulk transfers, preserving lossless delivery under the simulated QUIC integration schedule.

## Plan

Replay with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=2427050527938544249 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(concurrent_groups_carry_bulk_transfers_losslessly)"`.

Trace the group publisher child wake path at `rs/moq-net/src/lite/publisher.rs:5727`, reached by `rs/moq-relay/tests/integration/quic_sim.rs:445`. Minimize the schedule, retain a regression for lossless delivery, and verify under random and PCT schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [/quest/0.22.0/sim-sweep-findings/README.md](/quest/0.22.0/sim-sweep-findings/README.md) - epic blocker
