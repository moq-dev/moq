# [M] Remove Chunks so Lease is kuic's sole receive API

## Goal

`kuic::recv::Stream::read()`, `Chunks`, and `Chunk` are removed before `kuic 0.1.0` publishes so `poll_lease()` / `Lease` is the sole receive API. `recv::Stream::release()` auto-frees stream state (and emits `MAX_STREAMS`) once `lease.is_fin() && lease.remaining() == 0`, `moq-tokio`, `moq-uring`, and `qmux` record `End::Finished` on that release so subsequent reads/leases cleanly return EOF, `moq-tokio` and `moq-uring` implement their `read`/`read_chunk`/`AsyncRead`/`poll_closed` helpers on `poll_lease(waiter, 1)`, `&kio::Waiter::noop()` (with its flow-control and eviction side effects) is documented on `poll_write` and `poll_lease`, and `verify-credit` (`ReceiveCredit.tla`) is updated and passes.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan` of batched QUIC I/O and the `kuic` 0.1 API audit):

- ✅ Remove `recv::Stream::read()`, `Chunks`, and `Chunk` before `kuic 0.1.0`, auto-free stream state in `release()` on a consumed FIN, and move driver `read`/`read_chunk`/`AsyncRead` onto `poll_lease(waiter, 1)` (rejected: keeping explicit `stop()` after FIN; keeping both `Chunks` and `Lease`).
- ✅ Keep `poll_write` and `poll_lease` as the sole public methods and document `&kio::Waiter::noop()` as the non-waiting form, explicitly noting its side effects (`DATA_BLOCKED`/`STREAM_DATA_BLOCKED` on blocked writes, recording `want` / sending `MAX_STREAM_DATA` / running `unstick()` eviction on pending leases) (rejected: exposing public `try_write`/`try_lease`; side-effect-free peek/try).

Implementation notes:

- `moq-net` (`rs/moq-net/src/transport.rs`, `RecvStream::poll_read_chunk`) and `qmux` (`rs/qmux/src/session.rs`) already use `poll_lease` exclusively (never `Chunks`).
- In `rs/kuic/src/connection/streams/recv.rs` and `lease.rs`:
  - Delete `Stream::read`, `Chunks`, `ChunksState`, `Chunk` re-export, and the mixed-mode guards that only existed to stop callers from combining `read()` with `poll_lease()`.
  - In `Stream::release(lease)`, once `lease.is_fin() && lease.remaining() == 0`, free the stream's `Recv` state via `stream_recv_freed` and `queue_max_stream_id` (returning any remaining credit and waking `ended`), matching `Chunks`'s FIN cleanup so callers do not leak stream IDs by omitting `stop()`.
  - Update the stale "stop it when done" docs in `rs/kuic/src/connection/streams/lease.rs` (around line 326) to document auto-free on consumed FIN `release()`.
  - Migrate `rs/kuic/src/tests/`, `rs/kuic/src/fuzz/connection.rs`, and `rs/kuic/src/connection/mux/tests.rs` off `read()` to `poll_lease`.
- In `rs/moq-tokio/src/quic/driver/recv.rs`, `rs/moq-uring/src/quic/driver/recv.rs`, and `rs/qmux/src/session.rs`:
  - **Preserve EOF after releasing a nonempty FIN lease:** FIN commonly arrives with the final data bytes (for example, `"abc"+FIN` or a lite subscriber consuming `GROUP_END` from a nonempty FIN lease and polling once more for EOF). Whenever `Lease::release` hands back a lease with `is_fin() && !has_remaining()`, `kuic` frees the stream, so `moq-tokio`, `moq-uring`, and `qmux` must record `End::Finished` (or equivalent finished state) at release time.
  - On `End::Finished`, subsequent `poll_lease` calls return an empty FIN lease (whose `release` and `Drop` are no-ops) without calling into `kuic`, and subsequent `read`/`read_chunk`/`poll_closed` calls return `Ok(None)` rather than hitting `Err(Closed)` (which would panic in `lost()` in Tokio/io_uring or return `Error::Closed` in QMux).
  - Update the stale "stop it when done" comments in `rs/qmux/src/session.rs` (around lines 765 and 833).
  - In `rs/moq-net/src/transport.rs` (`RecvStream::poll_read_chunk`, line 1151) as well as `moq-tokio` and `moq-uring`'s `poll_read_buf`, `poll_read_chunk`/`read_chunk`, and `poll_closed`: always call `lease.release()` before returning `Ok(None)` when `!lease.has_remaining()` (an empty FIN lease arriving after the last data chunk was already read), rather than dropping the lease (which restores it and would leave the stream ID occupied until the handle drops or stops).
- Verification:
  - Add regression tests across `moq-tokio`, `moq-uring`, and `qmux` for both FIN shapes: (a) single-frame `"abc"+FIN` (consume all bytes from the FIN lease, call `release()`, then call `poll_lease` / `read_chunk` again and assert clean EOF with no panic and no `Closed` error) and (b) separately arriving FIN after the last data chunk has already been read and released (assert `read_chunk` releases the empty FIN lease, returns `Ok(None)`, and frees the stream / issues `MAX_STREAMS` while the receive handle stays alive).
  - Update `rs/moq-net/verify/credit/ReceiveCredit.tla` and its configs (`verify-credit` skill) to drop plain-read (`Chunks`) states and model auto-free on consumed FIN `release()`, and run TLC until all configs pass.
  - Run `just ci` and `just test interop --all` (since `kuic` receive behavior affects drivers and tests).

Public API: breaking in unpublished `kuic 0.1.0` (`recv::Stream::read`, `recv::Chunks`, `recv::Chunk` removed; `recv::Stream::release` auto-frees on consumed FIN). Wire: none.

The maintainer settled partial reads on reset. Deliver the unread lease tail, then report reset, returning consumed credit on release. [Decision](https://github.com/moq-dev/moq/pull/10378#issuecomment-7362555371)

## Waiting

- Maintainer: If the peer resets after kuic has handed out a FIN lease but before the application releases its last byte, what should the application observe after the buffered bytes?
  - Report reset (Recommended) - have kuic determine completion at release and return that result to the drivers, so a reset received before release reaches the reader.
  - Report EOF - treat handing out the FIN lease as the final decision and document that a later reset cannot supersede it.

## Related

- [Finalize kuic 0.1 public API for MoQ](/quest/m2/kuic-api/README.md) - parent epic
- [Eliminate per-packet and per-ACK hot-path allocations and copies in kuic](/quest/m4/perf/quic-hot-path-allocs.md) - owns `Leased::fill` temp `Vec` and spurious `poll_lease` wakeups
