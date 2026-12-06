# [S] moq-tokio: report live-QUIC HTTP/3 CONNECT read failures as H3_MESSAGE_ERROR

## Goal

Report HTTP/3 CONNECT stream read and capsule failures on a live QUIC
connection distinctly from a clean close in `moq-tokio`, closing QUIC with
`H3_MESSAGE_ERROR` (`0x010e`) instead of WebTransport application code 0.

Non-goals: changing the already-closed QUIC / idle-timeout path fixed by
[moq-dev/moq#10548](https://github.com/moq-dev/moq/pull/10548).

## Plan

Decided 2026-12-06 (maintainer, `/quest-import` of
[moq-dev/moq#10806](https://github.com/moq-dev/moq/issues/10806)): ✅ reuse the
existing `web::Error::Http3 { code, reason }` variant with RFC 9114
`H3_MESSAGE_ERROR` (`0x010e`) and close QUIC with `H3_MESSAGE_ERROR`, while
reporting a clean CONNECT FIN with no capsule as `Error::Closed(0, "")` per
draft-ietf-webtrans-http3 section 4.5 (rejected: adding a new `web::Error`
variant, which expands public API surface; closing with a mapped WebTransport
application code, which blurs framing errors with application closes).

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
- Split the live-QUIC `end` arm in `Session::run_recv`:
  - `Ok(None)` (clean CONNECT FIN with no capsule while QUIC is open): record
    `Error::Closed(0, String::new())` and close QUIC with `error_to_http3(0)`.
  - `Err(err)` (CONNECT stream reset or malformed/truncated capsule while QUIC
    is open): record `Error::Http3 { code: H3_MESSAGE_ERROR, reason }` (already
    mapped to `CloseKind::Transport` and preserved by `CloseReason::map`) and
    close QUIC with `H3_MESSAGE_ERROR` (`0x010e`).
- Update/add tests in `rs/moq-tokio/src/quic/web/session.rs` covering
  `Session::run_recv` and `Session::closed()` for malformed or truncated
  capsules, CONNECT stream resets while QUIC is open, and clean CONNECT FIN
  without a capsule.

Public API: none (reuses existing `Error::Http3` and `Error::Closed` variants;
behavior fix). Wire: sends `H3_MESSAGE_ERROR` (`0x010e`) instead of
`error_to_http3(0)` on CONNECT read/capsule failure while QUIC is open.

## Closes

- [#10806](https://github.com/moq-dev/moq/issues/10806)
