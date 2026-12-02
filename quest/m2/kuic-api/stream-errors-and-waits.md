# [M] Clean up kuic stream/datagram errors, non-poll duplicates, and connection accessors

## Goal

Before `kuic 0.1.0` publishes, `kuic`'s stream, datagram, and connection APIs return what callers use without second lookups, mixed error domains, or unused duplicates:

- `datagram::Error` (`TooLarge`, `Unsupported`) is split out of `send::Error`.
- `send::Error::Stopped(VarInt)` and `recv::Error::Reset(VarInt)` carry their peer codes directly.
- `Connection::congestion_state()` is removed (drivers use `Connection::probes()`).
- Unused non-poll duplicates (`Streams::open`, `Streams::accept`, `Datagrams::recv`, `send::Stream::acked`) are removed so `poll_*` + `&kio::Waiter::noop()` is uniform.
- `Connection::stream_receive_window()` returns `NonZeroU64` (matching `receive_window()`), and `ConnectionHandle`'s inner `usize` is private.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan` of batched QUIC I/O and the `kuic` 0.1 API audit):

- ✅ Apply all of these structural cleanups in `m2` before `0.1.0` publishes (rejected: errors and non-poll duplicates only; skipping).
- ✅ Pair with the settled `Waiter::noop()` rule from [lease-only-recv](/quest/m2/kuic-api/lease-only-recv.md): removing the four unused non-poll duplicates (`Streams::open`, `Streams::accept`, `Datagrams::recv`, `send::Stream::acked`, all 0 external callers) makes every waitable operation on `kuic` a single `poll_*` entry point.

Implementation notes:

- **Error shapes (`rs/kuic/src/connection/streams/send.rs`, `recv.rs`, `datagrams.rs`, `mux/mod.rs`):**
  - Introduce a dedicated datagram send error enum (`TooLarge`, `Unsupported`; `#[non_exhaustive]`) for `Datagrams::send` (and `mux::Datagrams::send`), removing `TooLarge` and `Unsupported` from `send::Error`.
  - Change `send::Error::Stopped` to `Stopped(VarInt)` so `moq-tokio`, `moq-uring`, and `qmux` no longer need a follow-up `stream.stopped()` lookup after a write or finish fails. Keep `send::Stream::stopped()` only if a non-failing check still has a caller (verify `moq-tokio/src/quic/driver/connection.rs:569`, which only tests `stopped().is_err()` for stream liveness).
  - Change `recv::Error::Reset` to `Reset(VarInt)` without discarding remaining reliable bytes on `RESET_STREAM_AT`: a smaller `want` can still lease bytes below `reliable_size`, and once fewer than `want` bytes remain, `poll_lease` returns `Err(Error::Reset(code))` directly. Simplify `moq-tokio`, `moq-uring`, and `qmux` error handling accordingly, and audit whether `recv::Stream::reset_code()` / `received_reset()` still have callers once `Reset(VarInt)` carries the code.
- **Remove `Connection::congestion_state()` (`rs/kuic/src/connection/mod.rs`, `forward.rs`):**
  - Update `moq-tokio/src/quic/driver/connection.rs` and `moq-uring/src/quic/driver/connection.rs` to call `conn.probes()` instead of `conn.congestion_state().probes()`.
  - Update the loopback congestion-controller test in `rs/moq-tokio/src/quic/backend.rs` (`default_reaches_the_live_connection` and siblings) to check through `probes()` / `Stats` or a `#[cfg(test)]` / internal hook rather than exposing `&dyn kongest::Controller` on `kuic::connection::Connection`.
- **Non-poll duplicates (`rs/kuic/src/connection/streams/mod.rs`, `datagrams.rs`, `send.rs`, `mux/mod.rs`):**
  - Make `Streams::open`, `Streams::accept`, `Datagrams::recv`, `mux::Datagrams::recv`, and `send::Stream::acked` `pub(crate)` (keeping internal tests working or switching them to `poll_*(&Waiter::noop(), ...)`).
- **Small type rough edges:**
  - Change `Connection::stream_receive_window(&self)` (and `mux::Connection::stream_receive_window(&self)`) from `u64` to `NonZeroU64` to match `receive_window()`.
  - Change `pub struct ConnectionHandle(pub usize)` in `rs/kuic/src/endpoint.rs` to `pub struct ConnectionHandle(pub(crate) usize)` and implement `fmt::Display` (or `id() -> usize` only if needed; `moq-tokio/src/quic/driver/connection.rs:164` only uses it for `debug_span!("drive", id = ...)`). Keep `From<ConnectionHandle> for usize` or drop it if unused.
- Verification: `just ci` and `kuic` + `moq-tokio` + `moq-uring` + `qmux` test suites.

Public API: breaking in unpublished `kuic 0.1.0` (listed above). Wire: none.

## Required

- [Remove Chunks so Lease is kuic's sole receive API](/quest/m2/kuic-api/lease-only-recv.md) - removes `Chunks` and its driver error paths first so this quest updates only the surviving `Lease` path

## Related

- [Finalize kuic 0.1 public API for MoQ](/quest/m2/kuic-api/README.md) - parent epic
