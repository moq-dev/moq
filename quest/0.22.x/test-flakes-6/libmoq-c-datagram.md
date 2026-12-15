# [S] Stabilize the installed C timestamp fixture under delayed delivery

## Goal

The installed ABI test in `rs/libmoq/c-tests/timestamps.c` verifies timestamp
handling without requiring a callback thread to run within 20 ms.

## Plan

[Review of the Rust fixture fix](https://github.com/moq-dev/moq/pull/11887)
found that the C fixture also waits for one datagram that can expire before
the reader runs. Reproduce with a delayed reader. Keep C timestamp write
validation and exact read coverage without changing production expiry or
adding a public clock override.
