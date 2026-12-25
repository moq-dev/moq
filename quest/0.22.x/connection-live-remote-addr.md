# [M] Expose live post-migration remote address in moq-tokio and moq-relay /sessions

## Goal

Expose a read-only handle taken from `moq_tokio::server::Request` before `ok()` (like `Request::quic_limits()`) that reads the peer's live post-migration `SocketAddr`, and make `moq-relay`'s `/sessions` output and `/sessions?remote=` filter follow the live remote address across both `moq-tokio` and `moq-uring` while keeping admission and per-IP caps anchored to the accept-time address.

Non-goals: adding a remote-address change notification stream yet (getter first), changing admission or per-IP connection caps after accept, or modifying `moq-tokio::Connection::set_addrs` (covered separately in [connection-live-addrs.md](/quest/0.22.x/connection-live-addrs.md)). Unblocks [moq-dev/bench#172](https://github.com/moq-dev/bench/issues/172).

## Plan

Decided 2026-12-25 (maintainer, `/quest-import` of [moq-dev/moq#14046](https://github.com/moq-dev/moq/issues/14046)): ✅ expose a handle taken from `Request` before `ok()` (like `Request::quic_limits()`, getter first, no notification stream yet) in `moq-tokio`, make `moq-relay` `/sessions` and `/sessions?remote=` follow the live remote address across both `moq-tokio` and `moq-uring` (updating `doc/bin/relay/http.md`), while keeping admission and per-IP caps on the accept-time address.

Verified state on `main`:
- `rs/moq-tokio/src/quic/backend.rs:1271, 1337`: admission keys on `incoming.remote_address().ip()`, and `conn.remote_address()` is snapshotted once into `crate::server::Link.remote` (`rs/moq-tokio/src/server.rs:1511`).
- `rs/moq-tokio/src/server.rs:1522-1530, 1655-1657, 1721`: `Request::quic_limits(&self) -> Option<QuicLimits>` returns a clonable handle to the underlying QUIC connection before `Request::ok(self)` consumes `Request` and returns `moq_net::Session`.
- `rs/moq-uring/src/quic/driver/connection.rs:230-232, 353-355`: `moq-uring`'s QUIC connection already exposes live `remote_address(&self) -> SocketAddr` from `self.shared.conn.borrow().remote_address()`.
- `rs/moq-relay/src/incoming.rs:292`: copies static `link.remote` once into `moq_auth::Request`.
- `rs/moq-relay/src/session.rs:200-226, 267, 567, 597-615`: `Registry::list` and `Filter::matches` read `entry.request.remote`, so `/sessions` and `/sessions?remote=` keep returning the pre-migration address after `Client::rebind`.
- `doc/bin/relay/http.md:55-60`: documents `GET /sessions` and the `remote` IP/CIDR query filter.

Implementation guidance:
- **`moq-tokio` (`rs/moq-tokio/src/server.rs`, `rs/moq-tokio/src/quic/backend.rs`)**:
  - Add a small clonable handle (e.g. `RemoteAddr` or `PeerAddr` via `Request::remote_addr(&self) -> Option<...>`, choosing a clear module-scoped name matching `QuicLimits`) exposing a synchronous getter returning the connection's current `SocketAddr` (updating as `kuic` migrates the peer address, and retaining the last known address after close).
  - Keep `Link.remote` and admission/per-IP limits (`rs/moq-tokio/src/quic/backend.rs:1271`) unchanged on the accept-time address.
- **`moq-uring` (`rs/moq-uring/src/quic/web.rs`, `rs/moq-uring/src/quic/driver/connection.rs`)**:
  - `moq-uring`'s connection `Shared` is single-threaded `Rc<Inner>` (`rs/moq-uring/src/quic/driver/connection.rs:20`), so the driver cannot hand a non-`Send` connection handle into `moq-relay`'s mutex-guarded session registry. Publish the peer's `SocketAddr` into a small shared `Send + Sync` cell (e.g. `Arc<Mutex<SocketAddr>>` or atomic/lock-free equivalent) whenever `kuic` migrates the peer address, and expose a matching `Send` getter handle on `moq-uring`'s incoming request so `moq-relay`'s `incoming.rs` abstraction works identically on both `moq-tokio` and `moq-uring`.
- **`moq-relay` (`rs/moq-relay/src/incoming.rs`, `rs/moq-relay/src/session.rs`)**:
  - Carry the live remote-address getter into the session registry entry alongside `entry.request` (leaving `entry.request.remote` as the accept-time address for admission and initial auth, or clearly defining closed-session behavior so a closed session reports its last observed live remote address).
  - Have `Registry::list` populate `View.remote` from the live getter and have `Filter::matches` (for `/sessions?remote=` and `/sessions/revalidate?remote=`) match against the live remote address.
  - Keep admission, per-IP caps, and `moq_auth::Event::Connect` on the accept-time address.
- **Tests & docs**:
  - Update `doc/bin/relay/http.md` to note that `GET /sessions` and `?remote=` reflect the peer's live post-migration address on QUIC sessions.
  - Add tests using `Client::rebind` (both direct `moq-tokio` server and `moq-relay` `/sessions` + `/sessions?remote=`, covering `moq-tokio` and `moq-uring` where supported) proving the address updates after migration while admission/per-IP caps stay keyed on the accept-time address.

Public API: additive (live remote-address getter handle on `moq_tokio::server::Request` and matching `moq-uring` accessor). Wire: none.

## Closes

- [#14046](https://github.com/moq-dev/moq/issues/14046)
