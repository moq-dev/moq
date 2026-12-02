# [S] Coalesce writes and wakes in moq-tokio, moq-uring, and Writer

## Goal

Eliminate frame-header/payload packet splits in `moq-net`'s `Writer`, early driver wakes while `moq-tokio`'s connection lock is held, and lone-FIN packet splits on short one-shot streams in `moq-tokio` and `moq-uring`, without adding stream corking or multi-stream `conn.batch`.

## Plan

Decided 2026-12-02 (maintainer, `/quest-plan` of batched QUIC I/O and the `kuic` 0.1 API audit):

- ✅ Drop multi-stream `conn.batch` (YANGI: MoQ has no caller holding multiple QUIC streams to write atomically) and keep only the concrete single-stream and lock-level wins in `m3`, so this additive work does not delay the `0.22.0` cut (rejected: dropping `finish_with` too; keeping poll-native `conn.batch`; placing in `m2`; adding stream corking in `kuic`).

Three focused changes:

1. **Wake coalescing on `moq-tokio`'s connection lock (`rs/moq-tokio/src/quic/driver/mutex.rs`):**
   - `Mutex<T>` is currently a plain `std::sync::Mutex` with no `kio::hold()`. Any `kuic` call that wakes `transmit` or a stream waiter inside a multi-step lock hold wakes the driver thread before the mutex unlocks, causing cross-thread lock bounce.
   - Hold `kio::Hold` alongside the `MutexGuard` (or switch to `kio::Lock` while preserving `lock_for_drop` / `poisoned` semantics) so wakes flush once immediately after the mutex unlocks.
2. **Header + payload coalescing in `moq-net`'s `Writer` (`rs/moq-net/src/coding/writer.rs`):**
   - `Writer::poll_write` currently drains `self.buffer` via `stream.poll_write(&[u8])` and then writes `buf` via `stream.poll_write_buf(&mut Buf)`: two separate locks, two `wake_transmit()` calls, and a window for header-only packets.
   - When `self.flushed < self.buffer.len()`, chain `&self.buffer[self.flushed..]` with `buf` via `bytes::Buf::chain` and pass the chained `Buf` to `stream.poll_write_buf(waiter, &mut chained)` (already supported by `moq_net::transport::poll::SendStream` and `kuic::send::Stream::poll_write`, zero public API change).
   - Split the returned `written` count cleanly between `self.flushed` (up to remaining header bytes, clearing `self.buffer` once drained) and the payload byte count returned to the caller (preserve `Writer::poll_write`'s contract: if only header bytes fit, either loop or return `Poll::Pending` only when `poll_write_buf` does, never returning `Ok(0)` for a non-empty `buf`). Update `self.written` and `self.ask()` accurately.
3. **Single-stream `finish_with` in `moq-tokio` and `moq-uring` (`rs/moq-tokio/src/quic/driver/send.rs`, `rs/moq-uring/src/quic/driver/send.rs`):**
   - Add `send::Stream::finish_with(self, mut buf: impl Buf) -> Result<Finished, Error>` (and poll form if helpful) that loops `poll_write` and calls `kuic`'s `finish()` in the same lock hold the instant `!buf.has_remaining()`.
   - When `buf` fits in flow control, payload and FIN land in one `STREAM` frame; when `buf` spans multiple windows, earlier chunks transmit without FIN and the final chunk carries FIN atomically.

Verification:

- Add a simulated-network test (`kuic::sim` / `moq-tokio` driver sim) checking:
  - Writing a buffered header + `Bytes` payload through `Writer::poll_write` emits one `STREAM` frame carrying both, with zero header-only packets.
  - Writing a small payload through `send::Stream::finish_with` emits one `STREAM` frame with `FIN` set, with zero lone-FIN frames.
- Run `just ci`.

Public API: additive (`send::Stream::finish_with` in `moq-uring::quic::send` and `test-support`-gated `moq-tokio::quic::driver::send`). Wire: none.

## Related

- [Finalize kuic 0.1 public API for MoQ](/quest/m2/kuic-api/README.md) - sibling `kuic` 0.1 API cleanup epic in `m2`
- [QUIC connection lock and packet dispatch profile](/quest/m4/perf/quic-lock-contention.md) - profiles `moq-tokio`'s connection `Mutex` contention
- [A runtime-free QUIC driver](/quest/m4/quic-sansio-driver.md) - future shared driver core under `moq-tokio` and `moq-uring`
