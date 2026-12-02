# Finalize kuic 0.1 public API for MoQ

## Goal

`kuic` publishes `0.1.0` in the `0.22.0` cut with a minimal, MoQ-focused public API: a single lease-based receive model, uniform `poll_*` waits, self-contained stream/datagram errors, and no dead quinn-inherited exports or unused config knobs.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan` of batched QUIC I/O and the full `kuic` 0.1 API audit):

- ✅ Finalize `kuic`'s pre-0.1 public API in `m2` (blocking the `0.22.0` cut that first publishes `kuic 0.1.0`) and place additive driver and `moq-net` write-coalescing work in `m3` ([quic-write-coalescing](/quest/m3/quic-write-coalescing.md)) (rejected: `kuic`-only; driver-only; putting all quests in `m2`; dropping).
- ✅ Keep `poll_write` and `poll_lease` as the sole public write/lease methods on `kuic` streams and document `&kio::Waiter::noop()` (including its flow-control and eviction side effects) rather than adding public `try_write`/`try_lease` (rejected: thin `Waiter::noop()` `try_*` wrappers; side-effect-free peek/try).
- ✅ Remove `recv::Stream::read()`, `Chunks`, and `Chunk` before `0.1.0`, auto-free stream state in `release()` on a consumed FIN, and move driver `read`/`read_chunk`/`AsyncRead` onto `poll_lease(waiter, 1)` (rejected: keeping explicit `stop()` after FIN; keeping both `Chunks` and `Lease`).
- ✅ Apply the full structural `kuic` 0.1 API cleanups (split `datagram::Error` including `ConnectionLost` from `send::Error`, carry `Stopped(VarInt)` and `Reset(VarInt)` directly, hide `Connection::congestion_state()` as `pub(crate)` behind `Connection::bandwidth_probes()`, remove unused non-poll duplicates, unify `stream_receive_window()` to `NonZeroU64`, and hide `ConnectionHandle.0`) (rejected: errors and non-poll duplicates only; skipping).
- ✅ Hide both zero-caller exports/methods and unused quinn-inherited config knobs behind `pub(crate)` (including collapsing `transport::Config::mtu: Option<mtu::Config>` to `mtu_discovery: bool`) (rejected: hiding exports/methods only; keeping all public).

Explicit non-goals for `kuic` 0.1:

- No per-stream corking in `kuic`: `&mut Connection` is already the sans-IO batch boundary, `poll_write` already takes `&mut impl Buf`, and corking creates cross-stream `write_limit`/`DATA_BLOCKED` starvation and retransmit-vs-new-data complexity.
- No send-side flow-control reservations or macro/HList write builders.
- No multi-stream `conn.batch` driver API (no MoQ consumer today).
- Keep `Endpoint::accept` (`moq-uring`), `start_accept`/`Accepting::accept`/`finish_accept` (`moq-tokio`), `ConnectionIdGenerator` + `InvalidCid` (`moq-tokio`'s `ServerIdGenerator`), and `kuic::connection::mux` (`qmux`) public.

## Related

- [API shape review before the cut](/quest/m3/release/api-review.md) - reviews the resulting `kuic` 0.1 surface before the `0.22.0` cut
- [Coalesce writes and wakes in moq-tokio, moq-uring, and Writer](/quest/m3/quic-write-coalescing.md) - additive driver and `moq-net` write batching
- [Eliminate per-packet and per-ACK hot-path allocations and copies in kuic](/quest/m4/perf/quic-hot-path-allocs.md) - owns `Leased::fill` temp `Vec`, spurious `poll_lease` wakeups, and `SendBuffer::ack` allocs
- [Redesign the QUIC I/O boundary around io_uring](/quest/m5/quic-io-boundary.md) - owns zero-copy RX/TX ring boundary and `Leased::extend` copy bounds
