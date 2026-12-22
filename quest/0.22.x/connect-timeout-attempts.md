# [M] Report failed addresses when a connect times out

## Goal

A native connect that times out after another attempt already failed reports
those failures with the timeout, such as a rejected certificate on `127.0.0.1`
while `[::1]` never answers. The dial still waits for the remaining addresses,
and the error stays retryable.

Non-goals: ending the dial early on a failure, and `@moq/net`, which never sees
the addresses a browser tries.

## Plan

Decided 2026-12-21 (maintainer, `/quest-import`): ✅ add an `Error` variant in
0.22 that carries the timeout and each failed attempt, and keep
`ConnectTimeout` for a dial with no earlier failure (rejected: changing
`ConnectTimeout` in 0.23; only logging a warning).

Cause: `failover::race` keeps failures in a local `Vec`
(`rs/moq-tokio/src/failover.rs:106`) and returns them only once every attempt
ends. The reconnect policy's deadline drops that future, and
`From<moq_net::reconnect::Failure>` (`rs/moq-tokio/src/error.rs:373`) has only
the duration to report.

- Record each failure somewhere that outlives the race, scoped to one connect
  attempt so a redial never reports the previous one's failures.
- The policy converts the timeout itself (`rs/moq-net/src/reconnect.rs:904`) and
  keeps it for the next `Dial` and the `Exhausted` message, so attaching the
  record on `Action::Abandon` is too late. Give `Reconnect` an additive hook,
  generic over `E`, that makes the dial's error from its `Failure`. `moq-tokio`
  attaches the record there, and `moq-net` stays unaware of addresses.
- `race_transport_connect` (`rs/moq-tokio/src/client.rs:882`) drops a failed
  QUIC or WebSocket arm the same way, so cover the QUIC, WebSocket, and TCP
  races through one record. The test ending at `client.rs:1832` says its QUIC
  arm fails before the deadline, but that arm may still be pending. Check, then
  fix its comment or its expected error.
- A `ws://` or `wss://` dial without an override skips `failover::race`: `qmux`
  passes the host to `TcpStream::connect` (`rs/qmux/src/ws.rs:249`), which keeps
  only the last address's error. Resolve and race its addresses in `moq-tokio`
  like the override arm (`rs/moq-tokio/src/websocket.rs:486`). That arm sets no
  deadline on its TLS connect and upgrade, while `qmux` bounds the TCP connect,
  TLS, and upgrade together (`rs/qmux/src/ws.rs:215`). Keep the configured
  `qmux::Config::handshake_timeout` on both arms, so a stalled handshake still
  fails before the connect timeout and is recorded.
- `failover::Attempt` needs an address and names no transport, but an arm can
  also fail before its address race (DNS, the `http://` fingerprint fetch) or
  after it (a refused WebTransport CONNECT). Carry a new `#[non_exhaustive]`
  type with the transport, the address when there is one, and the error, in a
  stable order. Make the variant `#[non_exhaustive]` too, and have its message
  name the timeout and every failure.
- `retry()` falls through to `Never` for an unlisted variant: list the new one
  as `Same`. `connect_error()`, `status()`, and `is_auth()` must not forward a
  verdict from inside it. An unanswered address could still have worked, and
  reconnect treats those verdicts as final.

Test with a paused clock: a refusal then a blackhole reports both, a blackhole
alone stays `ConnectTimeout`, a slow address still wins after a refusal, an
auth refusal inside the timeout stays retryable, a second attempt starts with an
empty record, a default `wss://` dial reports its refused address, and one whose
TLS or upgrade stalls ends at the handshake timeout. Then run the issue's
`tls://localhost` reproduction.

Public API: additive, one variant on the `#[non_exhaustive]` `moq_tokio::Error`
and the type it carries, and the `moq_net::Reconnect` hook. Wire: none.

## Closes

- [#12865](https://github.com/moq-dev/moq/issues/12865)
