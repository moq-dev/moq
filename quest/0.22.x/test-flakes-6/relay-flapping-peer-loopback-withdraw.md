# [S] moq-relay: bursts_cross_a_flapping_peer::loopback withdraws the route while the link is up

## Goal

Find and fix why `moq-relay::drills bursts_cross_a_flapping_peer::loopback` can fail with "the route was withdrawn while the peer link was up" (`rs/moq-relay/tests/drills.rs`, `cross_cluster`). Add a regression check that fails before the fix.

## Plan

Seen once in a full local `just ci` on [moq-dev/moq#11366](https://github.com/moq-dev/moq/pull/11366) (head `bf2356f68f`). The same drill then passed twice on its own. That PR only moves kuic keep-alive probes earlier, so it cannot lengthen any silence. On loopback, the relays take the drills' client QUIC tuning (a 2 s idle timeout, probing about every 600 ms) on the wall clock. So the suspected cause is the peer session idling out, or turning stale, while a loaded host starves it. That is a suspicion, not a finding: confirm it from the withdrawal's cause (session close reason or stale signal) before fixing. Then move the edge-peer liveness onto an event or a controlled clock rather than a wall-clock deadline, per the epic's rules.
