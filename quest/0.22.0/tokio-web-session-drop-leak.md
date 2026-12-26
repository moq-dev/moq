# [S] Close moq-tokio HTTP/3 WebTransport sessions when the last handle drops

## Goal

Dropping the last user-held `moq_tokio::quic::web::Session` (and its handed-out streams) without calling `Session::close()` immediately closes the underlying QUIC connection and terminates `Session::run_recv` and `ConnectionDriver`, matching raw QUIC sessions, `moq-uring`'s `Handles::drop`, and `Session::close`'s own contract (`rs/moq-tokio/src/quic/web/session.rs:394-395`).

Non-goals:
- Keep `phase = "additive"` (`just api-diff --deny` passes) with no public API or wire changes.
- Do not change explicit `Session::close()`'s async capsule-delivery and quiesce behavior (tracked separately in [kuic-quiesce](/quest/0.24/kuic-quiesce.md) and [chromium-close-quiesce](/quest/parked/chromium-close-quiesce.md)).

## Plan

### Root cause and call chain

1. `moq_tokio::quic::driver::connection::ConnectionRef::drop` (`rs/moq-tokio/src/quic/driver/connection.rs:801-817`) only invokes `conn.implicit_close()` when `ConnectionInner.shared.ref_count` drops from `1` to `0`.
2. When an HTTP/3 WebTransport session is constructed in `Session::new` (`rs/moq-tokio/src/quic/web/session.rs:102-142`), it spawns `Self::run_recv(conn2, connect.recv, close)` (`session.rs:138-140`). That background task owns two `ConnectionRef`-backed handles (`conn2: Connection` and `connect.recv: recv::Stream`), permanently holding `ref_count >= 2` while `run_recv` is waiting on the CONNECT recv stream.
3. Unlike `moq-uring`, which wraps user-visible session and stream ownership in `Rc<Handles>` with `impl Drop for Handles` (`rs/moq-uring/src/quic/web.rs:958-1033`) explicitly so background tasks (`run_recv`, graceful close) cannot keep an unreachable session alive, `moq-tokio`'s `Session` (`rs/moq-tokio/src/quic/web/session.rs:34-40`) has **no `Handles` wrapper and no `Drop` implementation**.

### Trigger scenario

A caller obtains a `moq_tokio::quic::web::Session` (HTTP/3 WebTransport) and drops all `Session` clones and streams without calling `Session::close()` (for example, on early return, task cancellation, or handshake/upgrade abort after `Session::new`):
- `Web` drops (dropping `settings` and `connect_send`, resetting our HTTP/3 control and CONNECT send streams), while `run_recv` stays parked holding `conn2` and `connect.recv` (`ref_count == 2`).
- `ConnectionRef::drop` never calls `implicit_close()`.
- Against a silent or network-partitioned peer, or with `quic.idle_timeout = none`, the QUIC connection, `ConnectionDriver`, and `run_recv` task leak indefinitely; with the default idle timeout they linger until idle timeout expires instead of closing on drop, violating `rs/moq-tokio/src/quic/web/session.rs:394-395`.

### Fix

1. Mirror `moq-uring`'s `Handles` ownership split (`rs/moq-uring/src/quic/web.rs:958-1033`) inside `rs/moq-tokio/src/quic/web/`:
   - Introduce an internal `Handles` struct wrapped in `Arc<Handles>` held by `Session` clones and by every handed-out `web::send::Stream` (`rs/moq-tokio/src/quic/web/send.rs:27-32`) and `web::recv::Stream` (`rs/moq-tokio/src/quic/web/recv.rs:19-24`) (so dropping `Session` while live streams are still used keeps the connection open, matching raw QUIC and `moq-uring`).
   - Background tasks (`Session::run_recv` and `Session::close_with_capsule`) must **not** hold `Arc<Handles>`; instead, `close_with_capsule` (`rs/moq-tokio/src/quic/web/session.rs:422-436`) holds `(Connection, Arc<Web>, Arc<CloseReason>)` directly so the HTTP/3 control/QPACK streams (`Web.settings`) stay open until the close capsule finishes while allowing user handles to drop immediately.
2. Implement `Drop for Handles`:
   - If `self.close` has not already been recorded (i.e. `Session::close()` was not called and the remote peer did not already close), record the local drop close and call `self.conn.close(0u32.into(), "dropped")` (with no capsule, matching `session.rs:394-395`).
   - If `Session::close()` already recorded `self.close` and spawned `close_with_capsule`, `Handles::drop` is a no-op so it never aborts an in-flight graceful close capsule.
   - Because `Handles::drop` closes the QUIC connection, `run_recv` and `ConnectionDriver` immediately observe the close and exit cleanly.

### Verification

- Add a deterministic regression test in `rs/moq-tokio` over an HTTP/3 WebTransport loopback connection (with idle timeout disabled or long, and with a peer that never responds after handshake): drop the client `web::Session` without calling `close()` and assert that the peer observes connection close promptly (not waiting for idle timeout) and that `run_recv` / driver tasks terminate cleanly.
- Verify existing `Session::close()`-then-immediate-drop tests still deliver the `CloseWebTransportSession` capsule with code and reason intact, and that dropping `Session` while holding a live `web::send::Stream` / `web::recv::Stream` keeps the session open until the last stream drops.
- Run `just check`.

Public API: none. Wire: none.

## Related

- [Close WebTransport sessions without rescanning every stream](/quest/0.24/kuic-quiesce.md) - touches the same `moq-tokio` WebTransport close path
- [Send a WebTransport close's capsule without waiting for the peer's resets](/quest/parked/chromium-close-quiesce.md) - explains `close_with_capsule` lifecycle constraints
