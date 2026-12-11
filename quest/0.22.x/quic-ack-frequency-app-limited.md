# [S] kuic adapts ACK_FREQUENCY for flows BBR3 holds in Startup

## Goal

An application-limited sender, such as a relay sending a viewer media far below its path's rate, gets the adaptive `ACK_FREQUENCY` request that a flow leaving Startup gets, so egress fan-out to viewers on fast paths receives and decrypts fewer ACKs, without doubling sparse flows' ACKs or slowing a probe that fills Startup.

## Plan

Found by [moq-dev/moq#11325](https://github.com/moq-dev/moq/pull/11325): `kuic` waits for `kongest::Controller::in_startup` to turn `false` before requesting a raised Ack-Eliciting Threshold, and BBR3 never leaves Startup while every round is application-limited (`check_full_bw_reached` skips app-limited samples). In `rs/kuic/src/tests/ack_frequency.rs`'s sweep (`cargo nextest run -p kuic --run-ignored only tests::ack_frequency::sweep`), 2 Mbit/s of video over a 50 Mbit/s path, or over 3 Mbit/s at a 100 or 200 ms RTT, sends no request and keeps every ACK.

An experiment on that PR returned `false` from BBR3's `in_startup` once `app_limited_rounds >= MAX_FULL_BW_COUNT`, the condition under which BBR3 lets a bandwidth probe fill Startup. Over five seeds against the sender without `ACK_FREQUENCY`:

| Workload | ACK packets | p99 frame delay | Late frames |
|---|---|---|---|
| video, 50 Mbit/s path | 1950 to 648 (-67%) | 32.5 to 35.5 ms | 0 to 0 |
| video, 3 Mbit/s, 100 ms RTT | 1935 to 677 (-65%) | 207.2 to 206.7 ms | 3 to 3 |
| video, 3 Mbit/s, 200 ms RTT | 1921 to 731 (-62%) | 516.8 to 607.9 ms | 18 to 22 |

The 200 ms RTT row loses tail latency, which needs explaining and fixing before the change ships. Latching out of Startup would also mean a later probe-filled Startup runs at about four ACKs per window instead of every other packet, and `kuic` never asks for 1 again mid-connection.

## Waiting

- Maintainer: Should BBR3's `in_startup` report `false` once three Startup rounds in a row were application-limited, so relay egress to viewers on fast paths gets adaptive ACK frequency?
  - Latch after three app-limited rounds, once the 200 ms RTT p99 regression is explained and fixed (Recommended) - reaches the fan-out the adaptive sender targets, cutting about two thirds of those ACKs
  - Keep Startup as BBR3's state - only flows that fill their path, such as bulk transfers or keyframes larger than the queue, get fewer ACKs

## Related

- [Reduce ACK packet count with configurable max_ack_delay and tail-room piggybacking](/quest/m3/quic-ack-packing-and-pto-duplication.md) - cuts standalone ACKs sent by the local receiver
