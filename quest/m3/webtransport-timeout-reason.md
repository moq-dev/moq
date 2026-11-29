# [XS] A WebTransport session that times out reports the timeout

## Goal

When a keep-alive or idle timeout ends a WebTransport session over HTTP/3, `Session::closed`
reports `IdleTimeout`, as it does over raw QUIC, instead of a normal close.

## Plan

Decided 2026-11-29 (maintainer, /quest-run): ✅ keep the re-review findings this quest tracks (rejected: drop them).

Found by the retroactive review of [moq-dev/moq#9698](https://github.com/moq-dev/moq/pull/9698).
The fixing PR lists it under `## Caused by` and adds a test that expires the keep-alive on a
WebTransport session and checks the reported reason.

- `read_capsules` returns `None` on a failed read as well as on a clean FIN
  (`rs/moq-tokio/src/quic/web/session.rs:197-202`), so `run_recv` records a synthetic
  `LocallyClosed` (`session.rs:164-172`). If that task runs before MoQ reads the close reason,
  `CloseReason::map` returns the recorded reason (`rs/moq-tokio/src/quic/web/error.rs:193`), so a
  `TimedOut` connection reports a normal close instead of `IdleTimeout` (`error.rs:225-226`).
  Have `read_capsules` tell a clean FIN from a failed read, and when the connection already has a
  close reason record nothing (or the connection's own error), keeping the synthetic
  `LocallyClosed` only for an orderly FIN with no capsule. Caused by
  [moq-dev/moq#9698](https://github.com/moq-dev/moq/pull/9698) (found by reviewer).

Public API: none. Wire: none.
