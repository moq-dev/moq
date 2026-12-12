# [S] Fix moq-uring's host wall reads in tests

## Goal

No `moq-uring` test reaches the host wall under `KIO_DENY_HOST_WALL=1`: `moq_uring::quic::driver::endpoint::Inner::demux` (38) and `qlog::Sink::directory` (7).

## Plan

- Opt real-socket integration tests out with `host_time()`; run the rest on a mocked clock.

## Hosts

- linux - io_uring
