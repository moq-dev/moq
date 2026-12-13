# [S] kuic adapts ACK_FREQUENCY for flows BBR3 holds in Startup

## Goal

An application-limited sender, such as a relay sending a viewer media far below its path's rate, gets the adaptive `ACK_FREQUENCY` request that a flow leaving Startup gets, so egress fan-out to viewers on fast paths receives and decrypts fewer ACKs, without doubling sparse flows' ACKs or slowing a probe that fills Startup.

## Plan

[moq-dev/moq#11325](https://github.com/moq-dev/moq/pull/11325) defers the first adaptive request while `kongest::Controller::in_startup()` is true. BBR3 skips application-limited samples in `check_full_bw_reached`, so a fast viewer may stay there for the entire stream. After a request, even a new controller on migration uses its window and the usual hysteresis.

The [interim decision](https://github.com/moq-dev/moq/pull/11325#issuecomment-7646111089) protects the first keyframe. With the gate removed, the corrected five-seed sweep (20 s of video, drained through the last deadline) measured the following against a sender without `ACK_FREQUENCY`.

| 2 Mbit/s video | ACK packets | p99 frame delay | Late frames |
|---|---|---|---|
| 50 Mbit/s, 40 ms RTT | 1953 to 638 | 32.5 to 35.1 ms | 0 to 0 |
| 3 Mbit/s, 100 ms RTT | 1945 to 628 | 207.2 to 206.3 ms | 1 to 1 |
| 3 Mbit/s, 200 ms RTT | 1940 to 628 | 517.0 to 573.7 ms | 14.8 to 18.8 |

At 200 ms all misses came from the first 667 ms of writes, with no loss. From the second keyframe onward p99 held at 257.2 ms. An earlier experiment using three application-limited rounds as the trigger also added four misses with the old cutoff. Compare against the corrected `tests::ack_frequency::sweep` in `just rs quic-sim` and check probe convergence.

Check the benefit on live traffic. Chromium 156.0.8078.4 advertised no `min_ack_delay` in 15 sent parameter records across six NetLogs, so it cannot receive these requests. In the ungated loopback test with 64 native viewers, the relay received 3932.6 to 3839.9 ACKs/s at 8 Mbit/s each and 1924.7 to 1920.4 at 2 Mbit/s. At the lower rate batching already yields about one ACK per frame.

## Waiting

- Maintainer: How should kuic reduce ACKs on application-limited streams while preserving the initial feedback that long paths need?
  - Defer the first request through initial window growth, then use sustained application-limited delivery to permit adaptation (Recommended) - verify the cold-start deadlines and probe response before changing the gate
  - Keep Startup dense throughout - avoids changing discovery and gives up savings on sustained application-limited transfers

## Related

- [Reduce ACK packet count with configurable max_ack_delay and tail-room piggybacking](/quest/0.22.x/quic-ack-packing-and-pto-duplication.md) - cuts standalone ACKs sent by the local receiver
