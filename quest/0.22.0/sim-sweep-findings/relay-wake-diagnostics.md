# [S] Keep relay wake diagnostics scheduler-local

## Goal

Make relay stats and cluster-drill wake diagnostics deterministic under simulated schedules while preserving `kio`'s cross-thread-wake probe invariant unchanged. The probe must continue to report wakes from another host thread, and relay tests must not be exempted from it.

## Plan

Replay `stats_end_with_the_driver` with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=18021509258820415379 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(stats_end_with_the_driver)"`. Its PCT replay uses `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=pct KIO_SIM_PCT=3:1000 KIO_SIM_SEED=14611524031756134028 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(stats_end_with_the_driver)"`. Replay `bursts_cross_a_cluster` with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=pct KIO_SIM_PCT=3:1000 KIO_SIM_SEED=11148177031583218359 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(bursts_cross_a_cluster)"`, and replay `bursts_cross_a_flapping_peer` with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=pct KIO_SIM_PCT=3:1000 KIO_SIM_SEED=16356620803399162977 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(bursts_cross_a_flapping_peer)"`.

Trace the real host-thread or OS-timer waker reached by `stats_end_with_the_driver` at `rs/moq-relay/src/cluster.rs:4241`; that line is the test itself, not a diagnostic to relax. Follow the cluster drills in `rs/moq-relay/tests/drills.rs:995-1020` and investigate candidate host threads such as `rs/moq-relay/src/cache/psi.rs:73` and `rs/moq-relay/src/cluster/model/handoff.rs:170`. Keep each waker on the simulator thread or route it through a simulated clock or channel so the existing cross-thread-wake probe remains meaningful. Do not exempt relay tests or weaken the probe. Verify the named test and both drills under the random and PCT schedules above with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [/quest/0.22.0/sim-sweep-findings/README.md](/quest/0.22.0/sim-sweep-findings/README.md) - epic blocker
