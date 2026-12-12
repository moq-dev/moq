# [S] kuic stream errors carry one meaning each

## Goal

A direct `kuic` caller acts on the error it got without probing again: `recv::Error::Reset`
always means the stream was freed, and `send::Stream::poll_acked` reports STOP_SENDING as
`Stopped(code)`, like writes and `finish`.

## Plan

From the 0.22 feature review ([moq-dev/moq#10382](https://github.com/moq-dev/moq/pull/10382)):

- `recv::Error::Reset` (`rs/kuic/src/connection/streams/recv.rs`) is returned both when the
  read freed the stream and when a lease asked for more than the bytes left before the reset
  (the stream stays readable for a smaller read). Give the second case its own outcome, then
  drop the `received_reset()` re-checks in `moq-tokio` (`quic/driver/recv.rs`), `moq-uring`
  (`quic/driver/recv.rs`), and `qmux` (`session.rs`).
- `send::Stream::poll_acked` (`streams/send.rs`) fails with `Closed` on STOP_SENDING; report
  `Stopped(code)` and drop the drivers' follow-up `stopped()` calls (`moq-tokio` and `moq-uring`
  `quic/driver/send.rs`).

The third item (QUIC `Datagrams::send` never returning `ConnectionLost`) was fixed by
[moq-dev/moq#10558](https://github.com/moq-dev/moq/pull/10558).

Public API: kuic's error enums are `#[non_exhaustive]`, so the new outcome is additive; the
changed meanings go in the kuic changelog. Wire: none.

## Closes

- [#10537](https://github.com/moq-dev/moq/issues/10537)
