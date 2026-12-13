# [XS] Restore moq-tokio server session-driver tracing span test

## Goal

Restore a fast loopback integration test in `rs/moq-tokio` asserting that the server session driver task spawned by `Request::ok` (`rs/moq-tokio/src/server.rs:1512`) inherits the caller's `tracing::Span`, so dropping `.instrument(tracing::Span::current())` fails the test immediately.

Non-goals: duplicating the full `io_uring` span tests in `rs/moq-relay/tests/integration/runtime_uring.rs`, or changing production logging format.

## Plan

Decided 2026-12-05 (maintainer, `/quest-import` of [moq-dev/moq#10759](https://github.com/moq-dev/moq/issues/10759)): ✅ restore a `moq-tokio` loopback test guarding `Request::ok`'s `.instrument(tracing::Span::current())`.

Culprit: [moq-dev/moq#10712](https://github.com/moq-dev/moq/pull/10712) (`2e57214165`) deleted `quic_driver_task_inherits_connection_span` from `rs/moq-tokio/tests/integration/broadcast.rs` while pruning redundant tests, leaving `rs/moq-tokio/src/server.rs:1512` completely untested on the tokio runtime (remaining span tests only cover `io_uring` in `runtime_uring.rs` and the relay's own log line in `smoke.rs`).

Guidance:

- Restore a focused loopback test in `rs/moq-tokio/tests/integration/broadcast.rs` (recover the deleted helper/test from `2e57214165^` as a reference and keep it minimal and fast).
- Accept a server request inside a named `tracing::info_span!` carrying fields (e.g. `conn{id=..., ...}`), trigger a session-driver log line (such as a track subscribe), and assert the captured driver log line carries the caller span's fields.
- Verify the test fails if `.instrument(tracing::Span::current())` in `rs/moq-tokio/src/server.rs` is temporarily removed.

Public API: none. Wire: none.

## Closes

- [#10759](https://github.com/moq-dev/moq/issues/10759)
