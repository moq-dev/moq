# [S] Preserve wakeups across cross-identity route changes

## Goal

Make `moq-net` cross-identity followers settle without lost wakeups and keep the replacement tie-break invariant under random and PCT simulation schedules.

## Plan

Replay with `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=random KIO_SIM_SEED=14136104003387599871 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(a_demoted_publisher_returns_once_its_rival_withdraws)"`. The PCT tie-break replay is `KIO_SIM_PROBE=1 KIO_SIM_SCHEDULE=pct KIO_SIM_PCT=3:1000 KIO_SIM_SEED=4761305685206603212 just rs test --workspace --exclude moq-gst --features moq-net/async,moq-relay/test-support -E "test(a_local_follower_returns_once_the_replacement_leaves)"`.

Trace the lost wakeup through `rs/moq-net/tests/integration/cross_identity.rs` and the route-change follower wake path, including the replacement selection at the two named tests. Minimize both schedules, preserve the regression assertions, and verify both tests under random and PCT schedules with `KIO_SIM_PROBE=1`.

Public API: none. Wire: none.

## Related

- [/quest/0.22.0/sim-sweep-findings/README.md](/quest/0.22.0/sim-sweep-findings/README.md) - epic blocker
