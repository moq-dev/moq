# [S] Report a WebTransport session closed before its streams fail

## Goal

`moq_tokio::quic::web::Session::poll_closed` (and so `moq-net`'s `Transport::poll_ending`) resolves no later than any stream fails because the session went away. A `moq-net` driver that sees a stream end with the session's close then always sees the session ending too. That way, on a multi-threaded runtime, a dying WebTransport session's AUTH stream loss is never treated as a revocation that empties the grant, and the session never closes with `Unauthorized` instead of the peer's reason.

## Plan

- In `rs/moq-tokio/src/quic/web/session.rs`, `run_recv` records the close (`close.set(err)`) and wakes the streams parked on WT_SESSION_GONE before `conn.close(...)` runs. `Session::poll_closed` (around line 562) reads only `conn.poll_closed`. Make `poll_closed` also resolve once `close` holds a recorded reason (for the peer's close), without changing the documented wait after a local `close()`.
- Add a regression test in `moq-tokio` that observes a stream failing on WT_SESSION_GONE and asserts `poll_closed` is ready at that moment.

Found by review of [moq-dev/moq#11465](https://github.com/moq-dev/moq/pull/11465), which fixed the same race at the AUTH layer for the in-memory and QUIC transports and for JS.
