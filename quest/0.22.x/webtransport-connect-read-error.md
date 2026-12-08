# [S] moq-tokio: report live-QUIC HTTP/3 CONNECT read failures distinctly from clean close

## Goal

Report HTTP/3 CONNECT stream read and capsule failures on a live QUIC
connection distinctly from a clean close in `moq-tokio`: send
`H3_MESSAGE_ERROR` (`0x010e`) on malformed or truncated capsules, preserve a
peer's CONNECT `RESET_STREAM` code instead of blaming a framing error, and
report a clean CONNECT FIN with no capsule as `Error::Closed(0, "")`.

Non-goals: changing the already-closed QUIC / idle-timeout path fixed by
[moq-dev/moq#10548](https://github.com/moq-dev/moq/pull/10548).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10806](https://github.com/moq-dev/moq/issues/10806)): ✅ reuse the
existing `web::Error::Http3 { code, reason }` variant with RFC 9114
`H3_MESSAGE_ERROR` (`0x010e`) for capsule framing/truncation decode failures on
a live QUIC connection, and report a clean CONNECT FIN with no capsule as
`Error::Closed(0, "")` per draft-ietf-webtrans-http3 section 4.5 (rejected:
adding a new `web::Error` variant, which expands public API surface; closing
framing failures with a mapped WebTransport application code).

Guidance:

- Root cause verified in `rs/moq-tokio/src/quic/web/session.rs:145-202` and
  `rs/moq-tokio/src/quic/web/error.rs:19-27,204,230-245` (after
  [moq-dev/moq#10548](https://github.com/moq-dev/moq/pull/10548)):
  - `Session::read_capsules` already returns
    `Result<Option<(u32, String)>, web_transport_proto::CapsuleError>`, and
    `Session::run_recv` already preserves `conn.close_reason()` when QUIC is
    already closed.
  - When `conn.close_reason()` is `None` (QUIC is still open), `run_recv`
    collapses both `Ok(None)` (clean FIN) and `Err(err)` (read/capsule error)
    into `LocallyClosed { code: error_to_http3(0), reason: "" }` (which maps to
    `CloseKind::Closed`) and closes QUIC with `error_to_http3(0)`.
  - Note that `web_transport_proto::Http3CapsuleReader` collapses `AsyncRead`
    errors inside `VarInt::read_optional` into `CapsuleError::UnexpectedEnd`
    and other reads into `CapsuleError::Io`, losing the underlying reset code.
    Because `rs/moq-tokio/src/quic/driver/recv.rs:302-308` already records
    `End::Reset(code)` on the stream when a read reaches a reset, borrow
    `&mut recv` into `Http3CapsuleReader` and read the recorded reset code
    through a `pub(crate)` accessor on `recv::Stream` when capsule reading
    fails (avoiding error-matching and avoiding a second copy of terminal
    state).
- Split the live-QUIC `end` arm in `Session::run_recv`:
  - `Ok(None)` (clean CONNECT FIN with no capsule while QUIC is open): record
    `Error::Closed(0, String::new())` and close QUIC with `error_to_http3(0)`.
  - Peer `RESET_STREAM(reset_code)` on CONNECT while QUIC is open: do not send
    `H3_MESSAGE_ERROR` (RFC 9114 reserves it for malformed messages, whereas a
    peer reset such as `H3_REQUEST_CANCELLED` carries the peer's chosen code).
    Decode via `web_transport_proto::error_from_http3(reset_code)` to
    `Error::Closed(wt_code, String::new())`, or `Error::Closed(0, String::new())`
    for `H3_REQUEST_CANCELLED` (`0x010c`), else `Error::Http3 { code:
    reset_code, reason: String::new() }`. Close QUIC with
    `error_to_http3(wt_code)` (`error_to_http3(0)` for `H3_REQUEST_CANCELLED`)
    so deployed peers still decode a clean cancel or WebTransport code as
    `Error::Closed`, echoing the raw `reset_code` only when it maps to no
    WebTransport code.
  - Capsule framing/truncation decode error (`CapsuleError` with no stream
    reset while QUIC is open): record `Error::Http3 { code: H3_MESSAGE_ERROR,
    reason }` (already mapped to `CloseKind::Transport` and preserved by
    `CloseReason::map`) and close QUIC with `H3_MESSAGE_ERROR` (`0x010e`).
- Update/add tests in `rs/moq-tokio/src/quic/web/session.rs` covering
  `Session::run_recv` and `Session::closed()` for malformed or truncated
  capsules, CONNECT stream resets (`H3_REQUEST_CANCELLED` and mapped WT code)
  while QUIC is open, and clean CONNECT FIN without a capsule.

Public API: none (reuses existing `Error::Http3` and `Error::Closed` variants;
behavior fix). Wire: sends `H3_MESSAGE_ERROR` (`0x010e`) on capsule decode
failure, and on CONNECT stream reset while QUIC is open sends the peer's mapped
WebTransport code (still `error_to_http3(0)` for `H3_REQUEST_CANCELLED`, so a
deployed peer sees no change for a clean cancel) or its unmapped H3 code,
instead of always sending `error_to_http3(0)`.

## Closes

- [#10806](https://github.com/moq-dev/moq/issues/10806)
