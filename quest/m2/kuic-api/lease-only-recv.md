# [M] Remove Chunks so Lease is kuic's sole receive API

## Goal

`kuic::recv::Stream::read()`, `Chunks`, and `Chunk` are removed before `kuic 0.1.0` publishes so `poll_lease()` / `Lease` is the sole receive API. `recv::Stream::release()` auto-frees stream state (and emits `MAX_STREAMS`) once `lease.is_fin() && lease.remaining() == 0`, `moq-tokio` and `moq-uring` implement their `read`/`read_chunk`/`AsyncRead`/`poll_closed` helpers on `poll_lease(waiter, 1)`, `&kio::Waiter::noop()` (with its flow-control and eviction side effects) is documented on `poll_write` and `poll_lease`, and `verify-credit` (`ReceiveCredit.tla`) is updated and passes.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan` of batched QUIC I/O and the `kuic` 0.1 API audit):

- ✅ Remove `recv::Stream::read()`, `Chunks`, and `Chunk` before `kuic 0.1.0`, auto-free stream state in `release()` on a consumed FIN, and move driver `read`/`read_chunk`/`AsyncRead` onto `poll_lease(waiter, 1)` (rejected: keeping explicit `stop()` after FIN; keeping both `Chunks` and `Lease`).
- ✅ Keep `poll_write` and `poll_lease` as the sole public methods and document `&kio::Waiter::noop()` as the non-waiting form, explicitly noting its side effects (`DATA_BLOCKED`/`STREAM_DATA_BLOCKED` on blocked writes, recording `want` / sending `MAX_STREAM_DATA` / running `unstick()` eviction on pending leases) (rejected: exposing public `try_write`/`try_lease`; side-effect-free peek/try).

Implementation notes:

- `moq-net` (`rs/moq-net/src/transport.rs`, `RecvStream::poll_read_chunk`) and `qmux` (`rs/qmux/src/session.rs`) already use `poll_lease` exclusively.
- In `rs/kuic/src/connection/streams/recv.rs` and `lease.rs`:
  - Delete `Stream::read`, `Chunks`, `ChunksState`, `Chunk` re-export, and the mixed-mode guards that only existed to stop callers from combining `read()` with `poll_lease()`.
  - In `Stream::release(lease)`, once `lease.is_fin() && lease.remaining() == 0`, free the stream's `Recv` state via `stream_recv_freed` and `queue_max_stream_id` (returning any remaining credit and waking `ended`), matching `Chunks`'s FIN cleanup so callers do not leak stream IDs by omitting `stop()`.
  - Check `poll_lease(waiter, 0)` / `poll_lease(waiter, 1)` semantics on a finished stream: returning an empty FIN lease, then freeing on `release()`, keeps `is_fin()` observable before state disappears.
  - Migrate `rs/kuic/src/tests/`, `rs/kuic/src/fuzz/connection.rs`, and `rs/kuic/src/connection/mux/tests.rs` off `read()` to `poll_lease`.
- In `rs/moq-tokio/src/quic/driver/recv.rs` and `rs/moq-uring/src/quic/driver/recv.rs`:
  - Reimplement `poll_read_buf`, `poll_read_chunk`/`read_chunk`, and `poll_closed` over `poll_lease(waiter, 1)` (mirroring `moq-net`'s 7-line `poll_read_chunk`), releasing after taking bytes and setting `End::Finished` on an empty FIN lease.
- Verification:
  - Update `rs/moq-net/verify/credit/ReceiveCredit.tla` and its configs (`verify-credit` skill) to drop plain-read (`Chunks`) states and model auto-free on consumed FIN `release()`, and run TLC until all configs pass.
  - Run `just ci` and `just test interop --all` (since `kuic` receive behavior affects drivers and tests).

Public API: breaking in unpublished `kuic 0.1.0` (`recv::Stream::read`, `recv::Chunks`, `recv::Chunk` removed; `recv::Stream::release` auto-frees on consumed FIN). Wire: none.

## Related

- [Finalize kuic 0.1 public API for MoQ](/quest/m2/kuic-api/README.md) - parent epic
- [Eliminate per-packet and per-ACK hot-path allocations and copies in kuic](/quest/m4/perf/quic-hot-path-allocs.md) - owns `Leased::fill` temp `Vec` and spurious `poll_lease` wakeups
