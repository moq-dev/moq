# [S] Resolve the libmoq timestamp round-trip hang

## Goal

`libmoq`'s `test::timestamps_round_trip_exactly` completes reliably with
exact frame, datagram, and JSON timestamps. Local `just ci` on
[the config redaction PR](https://github.com/moq-dev/moq/pull/11611)
reported it slow at 60 seconds and terminated it at 120 seconds. The
test uses an in-process origin and never dials a peer.

## Plan

Identify the stalled iteration and callback in `rs/libmoq/src/test.rs`.
The subscription wait in `wait_datagram_reader` has a deadline, but the
data and terminal callbacks in `Callback::recv` wait indefinitely.
Trace delivery and cancellation, reproduce the ordering with a controlled
delay, and fix the missed event without retries or longer timeouts.
