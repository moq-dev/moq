# [S] Fix intermittent non-reply UDP datagram in embed::worker_tokio_webrtc_feed

## Goal

Reproduce and fix why `embed::worker_tokio_webrtc_feed` (`rs/moq-relay/tests/integration/embed.rs:410-474`) received a non-`reply` datagram (`0x4d...`, matching the QUIC short-header / stateless-reset fixed bit) while preserving the exact-reply and QUIC-source-port assertions.

## Plan

Observed during local Linux x86_64 `just ci` on [moq-dev/moq#11620](https://github.com/moq-dev/moq/pull/11620): `rs/moq-relay/tests/integration/embed.rs:452` received `4d 0e 85 9c cb 9c 13 08 99 d3 87 bb 26 29 f0 f7` instead of `b"reply"` after all 16 peers reached the feed (two earlier full runs passed). The test buffer held only 16 bytes and asserted the payload before checking `from.port() == quic.port()`.

Steps:
- Capture the full datagram length, payload, and both peer/source addresses on mismatch before changing any filter logic.
- Diagnose whether a `SO_REUSEPORT` relay worker emitted a QUIC stateless reset in response to one of the test packets, or whether stray loopback traffic hit the peer's ephemeral port (do not blindly filter `from == quic` before proving the source).
- Fix the root cause (in the relay worker/demux path if the worker sent it, or in test socket isolation if external loopback traffic reached the ephemeral port) while keeping both the exact `b"reply"` assertion and the `from.port() == quic.port()` assertion, and cover the root cause with a deterministic regression test.

Public API: none. Wire: none.

## Closes

- [#12061](https://github.com/moq-dev/moq/issues/12061)
