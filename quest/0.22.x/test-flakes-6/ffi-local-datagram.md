# [S] Make the local UniFFI datagram round trip independent of scheduling

## Goal

`raw_track_datagram_roundtrip` in `rs/moq-ffi/src/test.rs` reads its exact
payload and timestamp even if the task pauses between write and receive.

## Plan

[Review of the libmoq fix](https://github.com/moq-dev/moq/pull/11887)
found the same exposure here. The local track captures the runtime clock
and its only datagram expires after 20 ms. Reproduce with a controlled
delay, then freeze the track clock at creation and verify delayed receipt.
