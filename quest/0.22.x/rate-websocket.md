# [S] WebSocket enforces bitrate caps

## Goal

A relay session over the WebSocket fallback is held to its `publish_rate`
and `subscribe_rate` like a QUIC session, and is admitted instead of refused.
When caps are reintroduced, HTTP `/fetch` and `/announced` must refuse them:
a request has no connection to meter.

## Plan

Token claims and HTTP grants carry optional caps as `moq_auth::Rate`
(`publish_rate`, `subscribe_rate`, bits per second), which QUIC sessions
enforce, and [the grant](/quest/parked/rate-grant.md) carries them in band. This
quest reuses that type. A transport without enforcement must not silently
discard a cap, so WebSocket admission keeps refusing caps until this wrapper
enforces them through a `Pacer` (`rs/moq-relay/src/auth/caps.rs`).

TCP applies backpressure when paced reads leave its receive queue full.

- **The bucket sits under the protocol**, as an IO wrapper on the upgraded
  socket (`rs/moq-relay/src/websocket.rs`, an HTTP/1.1 upgrade on its own
  socket), with a cap handle set after `admit`. A capped WebSocket over h2
  extended CONNECT (RFC 8441), should the listener ever enable it, shares a
  socket and is refused. A bucket
  at the WebSocket message layer would accept a whole message (up to
  `max_message_size`) before charging it, so the burst would be one message,
  not about a second of `rate`.
- **Leave receive buffer sizing to TCP**, following the
  [RTMP receive-pacing decision](https://github.com/moq-dev/moq/pull/10041#issuecomment-7292607817).
  The bucket bounds bytes read by the relay. TCP may queue additional bytes
  before backpressure reaches the publisher. On egress, set `SO_SNDBUF` to
  about the burst because queued writes can drain faster than the cap. The
  accepted socket is reachable through `listener::Stream::tcp`
  (`rs/moq-relay/src/listener/demux.rs`). Behind a TCP-terminating proxy,
  these controls apply to the relay's connection.
- Reads stop at the bucket, so the client's TCP window closes; writes stop
  at the bucket, so a subscriber sees the cap. Set at auth and reset on
  revalidation. On Linux, also evaluate `SO_MAX_PACING_RATE` (FQ qdisc) to
  offload egress bitrate pacing to the kernel with no user-space timers. The
  io_uring stream sessions get the same wrapper once they serve WebSocket.
  WebSocket admission accepts capped roles only once this wrapper enforces them.

Tests: the relay reads within the bucket's cap and burst, and a client
writing continuously experiences TCP backpressure. Delivery to a capped
subscriber follows the cap and burst, and a cap change applies to a live session.
