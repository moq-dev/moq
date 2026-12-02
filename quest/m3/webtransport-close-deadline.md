# [S] A WebTransport close finishes when the peer withholds flow-control credit

## Goal

`moq-tokio`'s WebTransport `Session::close` finishes within a bounded time
even when the peer keeps the connection alive but stops granting flow-control
credit: once the deadline passes, the QUIC connection closes and
`Session::closed()` resolves, so the detached close task and its connection no
longer leak until `Endpoint::close`. A reading peer still receives the close
code and reason.

Not goals: `moq-uring`, whose close is already bounded (`CLOSE_GRACE` in
`rs/moq-uring/src/quic/web.rs`), and WebTransport wire framing.

## Plan

Decided 2026-12-01 (maintainer, /quest-import of
[#10109](https://github.com/moq-dev/moq/issues/10109)): ✅ one shared close
deadline of `max(3*RTT, 100ms)`, the value `quiesce` already uses, bounding the
close capsule's `write_all`, its FIN ACK, and the peer's close together, on
`main` only (rejected: a `release` backport or `web-transport-moq` bump for the
published line; a separate longer cap, such as `moq-uring`'s 1 s). It ships in
the first release from `main` after it lands. `web-transport-quinn` and
`web-transport-noq` on moq-dev/web-transport `main` already run all three under
one deadline.

In `close_with_capsule` (`rs/moq-tokio/src/quic/web/session.rs`), `quiesce`
and the final `conn.closed()` wait are bounded, but `send.write_all(&frame)`
on the CONNECT stream and `send.await` for the DATA frame and FIN's ACK are
not. The write needs connection credit (kuic's `write_now` blocks on
`max_data`), so a peer that never reads holds the close forever. The reporter
reproduced it on the published `moq-tokio` 0.19.38 through
`web-transport-moq` 1.3.5; `main` has its own copy of the same shape.

- Reproduce first: a peer with a small receive window that never reads a
  uni stream holds a server's close past the deadline, on a paused clock.
- Bound the write, the FIN ACK, and the peer close under the one deadline,
  then close the connection with the HTTP/3 code.
- `close_waits_for_capsule_ack` and `close_ack_wait_ends_with_connection`
  assert a stalled socket stays open past 1 s. Rewrite them to the new
  contract: the connection closes at the deadline, and a peer whose ACK
  arrives in time still reads the code. A capsule lost to loss recovery past
  the deadline is accepted: the browser then sees a plain connection close.
- Renaming the private helper `close_with_capsule` is a local choice.

## Closes

- [#10109](https://github.com/moq-dev/moq/issues/10109) - moq-tokio: a WebTransport capsule close never finishes when the peer withholds flow-control credit
