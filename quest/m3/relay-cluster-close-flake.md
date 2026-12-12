# [XS] Fix shutdown-during-setup race in a_relay_shutdown_closes_its_cluster_dials

## Goal

Eliminate the intermittent `"dropped"` vs `"client shutdown"` flake in `moq-relay`'s `cluster_close::a_relay_shutdown_closes_its_cluster_dials` (`rs/moq-relay/tests/integration/cluster_close.rs:55`) under heavy host load.

## Plan

- The test triggers `trigger.start()` as soon as the bare server accepts the dial's QUIC connection, before the cluster dial finishes setting up its session, so shutdown can race setup and close the link as `"dropped"` instead of `"client shutdown"`.
- Either ensure the relay sends `"client shutdown"` on a cluster dial that is still in setup, or synchronize the test on setup completion if shutting down before setup is genuinely expected to drop.
- Verify deterministically without sleeps or retries.

## Closes

- [#10707](https://github.com/moq-dev/moq/issues/10707)
