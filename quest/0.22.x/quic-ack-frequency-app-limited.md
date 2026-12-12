# [S] kuic adapts ACK_FREQUENCY for flows BBR3 holds in Startup

## Goal

An application-limited sender, such as a relay sending a viewer media far below its path's rate, gets the adaptive `ACK_FREQUENCY` request that a flow leaving Startup gets, so egress fan-out to viewers on fast paths receives and decrypts fewer ACKs, without doubling sparse flows' ACKs or slowing a probe that fills Startup.

## Plan

Found by [moq-dev/moq#11325](https://github.com/moq-dev/moq/pull/11325): `kuic` waits for a path's controller to first leave Startup (`kongest::Controller::in_startup`, latched per path as `PathData::left_startup`) before requesting a raised Ack-Eliciting Threshold, and BBR3 never leaves Startup while every round is application-limited (`check_full_bw_reached` skips app-limited samples). In `rs/kuic/src/tests/ack_frequency.rs`'s sweep (`cargo nextest run -p kuic --release --run-ignored only -E 'test(=tests::ack_frequency::sweep)'`, nightly in `just rs quic-sim`), 2 Mbit/s of video over a 50 Mbit/s path, or over 3 Mbit/s at a 100 or 200 ms RTT, sends no request and keeps every ACK. The same holds after a migration to a new address: its fresh controller asks for 1 until it leaves Startup, which an application-limited flow never does, so a `quicly` peer keeps ACKing every packet.

An experiment on that PR treated BBR3 as out of Startup once `app_limited_rounds >= MAX_FULL_BW_COUNT`, the condition under which BBR3 lets a bandwidth probe fill Startup. Over five seeds against the sender without `ACK_FREQUENCY`:

| Workload | ACK packets | p99 frame delay | Late frames |
|---|---|---|---|
| video, 50 Mbit/s path | 1950 to 648 (-67%) | 32.5 to 35.5 ms | 0 to 0 |
| video, 3 Mbit/s, 100 ms RTT | 1935 to 677 (-65%) | 207.2 to 206.7 ms | 3 to 3 |
| video, 3 Mbit/s, 200 ms RTT | 1921 to 731 (-62%) | 516.8 to 607.9 ms | 18 to 22 |

The 200 ms RTT row loses tail latency, which needs explaining and fixing before either option below ships. Measure it after the sweep keeps receiving until the last frame's deadline: today it stops when production stops and counts every frame still in flight as late, which inflates long-RTT rows on both sides.

## Waiting

- Maintainer: How should application-limited flows, which BBR3 holds in Startup, get adaptive ACK frequency on relay egress to viewers on fast paths?
  - Drop the Startup gate and derive the request from the window alone, once the 200 ms RTT p99 regression is explained and fixed (Recommended) - the 10-packet initial window already yields 2, so early Startup still gets at least four ACKs per window (section 8's bound); it removes `Controller::in_startup`, `PathData::left_startup`, and the migration reset to 1, and reaches the fan-out the adaptive sender targets, cutting about two thirds of those ACKs
  - Treat three application-limited Startup rounds in a row as leaving Startup - keeps dense feedback for a probe that fills Startup, at the cost of a second signal from `kongest`
  - Keep Startup dense - only flows that fill their path, such as bulk transfers or keyframes larger than the queue, get fewer ACKs

## Related

- [Reduce ACK packet count with configurable max_ack_delay and tail-room piggybacking](/quest/m3/quic-ack-packing-and-pto-duplication.md) - cuts standalone ACKs sent by the local receiver
