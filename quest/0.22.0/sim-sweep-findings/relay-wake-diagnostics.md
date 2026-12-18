# [S] Keep relay wake diagnostics scheduler-local

## Goal

Make relay stats and cluster-drill wake diagnostics deterministic under simulated schedules without treating a wake from another host thread as a simulation failure.

## Plan

Replay `stats_end_with_the_driver` with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=18021509220415379 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(stats_end_with_the_driver)"`. The PCT seed is `14611524031756134028`. Replay `bursts_cross_a_cluster` with PCT seed `11148177031583218359` and `bursts_cross_a_flapping_peer` with PCT seed `16356620803399162977` using the same workspace command and `test(<name>)` filter.

Trace the diagnostic in `rs/moq-relay/src/cluster.rs:4241` and the drill harness in `rs/moq-relay/tests/drills.rs:995-1020`. Seeds do not control host-thread timing, so scope the fix to the probe or diagnostic boundary rather than changing relay behavior. Preserve the wake invariant and verify the named test and both drills under random and PCT schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [/quest/0.22.0/sim-sweep-findings/README.md](/quest/0.22.0/sim-sweep-findings/README.md) - epic blocker
