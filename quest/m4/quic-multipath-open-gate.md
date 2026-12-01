# [S] A path waiting to send starts its clocks when it can

## Goal

A path a kuic client opens before it may send on it, because the
handshake is not yet confirmed or the peer's connection ID for it has not
arrived, starts its validation, idle, keep-alive, and liveness timers when
it first can send, not when `open_path` returned. A HANDSHAKE_DONE or
PATH_NEW_CONNECTION_ID that arrives late, as one lost and repeated does,
then never fails a path that sent nothing, so it never spends a path ID on
`ValidationFailed` for a wait that was not its own. No public API changes.

## Plan

Decided 2026-12-01 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7316735826)):
✅ a client may open a path once the handshake completes and sends nothing
on it until the handshake is confirmed, with no new API, kept for
simplicity, with a more exact gate as a later item: this quest (rejected:
waiting for confirmation behind a public `poll_confirmed`; waiting behind
`OpenError::Unconfirmed` and a retry).

Today `insert_path` (`rs/kuic/src/connection/multipath.rs`) arms the
path's validation timer at three of its probe timeouts, and its idle,
keep-alive, and liveness timers, as the path opens, while `transmit_on`
holds a path other than path 0 until the client's Handshake keys are gone
and returns early for one without the peer's connection ID. The new
path's probe timeout starts from the initial RTT, about a second, so a
HANDSHAKE_DONE delayed past three seconds fails the path unsent.

Recommended, open to review:

- Keep a path that cannot send yet in the state it already reports,
  `State::Validating`, and arm its timers at the first moment it can: when
  HANDSHAKE_DONE confirms the handshake, or when the peer's first
  connection ID for it arrives, whichever comes last.
- One place decides whether a path may send, which both `transmit_on` and
  the arming read, so the hold and the clocks cannot disagree.
- Test with a HANDSHAKE_DONE lost several times while a path waits, and
  with the peer's connection ID arriving seconds after `open_path`: the
  path validates either way, and the existing
  `open_path_once_connected` and `open_path_before_its_connection_id`
  tests still pass.

## Related

- [Paths on Linux](/quest/m3/quic-multipath/paths-linux.md) - its driver opens paths as the connection comes up, the case this makes exact
