# [S] moq-relay: bursts_cross_a_flapping_peer::loopback withdraws the route while the link is up

## Goal

Find and fix why `moq-relay::drills bursts_cross_a_flapping_peer::loopback` can fail with "the route was withdrawn while the peer link was up" (`rs/moq-relay/tests/drills.rs`, `cross_cluster`). Add a regression check that fails before the fix.

## Plan

Seen once in a full local `just ci` on [moq-dev/moq#11366](https://github.com/moq-dev/moq/pull/11366) (head `bf2356f68f`). The same drill then passed twice on its own. That PR only moves kuic keep-alive probes earlier, so it cannot lengthen any silence. On loopback, the relays take the drills' `quic()` tuning (a 2 s idle timeout and a 250 ms `ping_interval`, `drills.rs:321`) on the wall clock.

The panic needs an `End` or `Offline` route event (`next_update`, `drills.rs:1441-1451`). A stale peer only ranks its routes as draining, which the drill still treats as active, so staleness cannot cause it. First trace that `End` or `Offline` back to the session close or route withdrawal that produced it, for example an idle timeout while a loaded host starved the session. Then fix that cause, preferring an event or a controlled clock over a wall-clock deadline, per the epic's rules.
