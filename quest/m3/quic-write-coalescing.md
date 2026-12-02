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
2. **Header + payload coalescing in `moq-net`'s `Writer` and production frame senders (`rs/moq-net/src/coding/writer.rs`, `rs/moq-net/src/lite/publisher.rs`, `rs/moq-net/src/ietf/publisher.rs`):**
   - `Writer::poll_write` currently drains `self.buffer` via `stream.poll_write(&[u8])` and then writes `buf` via `stream.poll_write_buf(&mut Buf)`: two separate locks, two `wake_transmit()` calls, and a window for header-only packets. Moreover, the production media send loops in `rs/moq-net/src/lite/publisher.rs` (lines ~3370, 8607) and `rs/moq-net/src/ietf/publisher.rs` (lines ~7916, 7962, 8520) explicitly call `writer.poll_flush(waiter)` on the encoded frame header before calling `writer.poll_write` / `poll_write_all` on the payload.
   - In `Writer::poll_write`, when `self.flushed < self.buffer.len()`, chain `&self.buffer[self.flushed..]` with `buf` via `bytes::Buf::chain` and pass the chained `Buf` to `stream.poll_write_buf(waiter, &mut chained)` (already supported by `moq_net::transport::poll::SendStream` and `kuic::send::Stream::poll_write`, zero public API change). Split the returned `written` count cleanly between `self.flushed` (clearing `self.buffer` once drained) and the payload byte count returned to the caller (preserving `Writer::poll_write`'s contract: if only header bytes fit, loop or return `Poll::Pending` only when `poll_write_buf` does, never returning `Ok(0)` for a non-empty `buf`). Update `self.written` and `self.ask()` accurately.
   - In the production lite and IETF frame send loops, skip the separate frame-header `poll_flush` whenever the frame's payload is already available, letting `Writer::poll_write` send header + payload together. Retain the separate group-header flush that establishes the `RESET_STREAM_AT` reliable-reset offset prefix.
3. **Single-stream `finish_with` / `poll_write_buf_fin` wired into real close paths (`rs/moq-tokio/src/quic/driver/send.rs`, `rs/moq-uring/src/quic/driver/send.rs`, `rs/moq-tokio/src/quic/web/`, `rs/moq-uring/src/quic/web.rs`, `rs/moq-net/src/transport.rs`, `rs/moq-net/src/coding/writer.rs`):**
   - Add `pub(crate) async fn finish_with(self, mut buf: impl Buf) -> Result<Finished, Error>` and `pub(crate) fn poll_write_fin(&mut self, waiter: &kio::Waiter, buf: &mut impl Buf) -> Poll<Result<usize, Error>>` on the Tokio and io_uring driver `send::Stream` (keeping them internal unless an external caller needs them), looping `poll_write` across flow-control windows and calling `kuic`'s `finish()` in the same lock hold the instant `!buf.has_remaining()`.
   - Wire `finish_with` into both WebTransport close paths (`rs/moq-tokio/src/quic/web/session.rs` `close_with_capsule` and `rs/moq-uring/src/quic/web.rs` capsule close) so the final `CloseWebTransportSession` capsule and FIN land in one `STREAM` frame.
   - Add an additive default method `SendStream::poll_write_buf_fin` on `moq_net::transport::poll::SendStream` (overridden by `moq-tokio` and `moq-uring` web `SendStream`s to delegate to `poll_write_fin`) so `moq-net` short streams that flush final buffered bytes and finish in one step (`Writer::closing` / single-message control or group ends) coalesce payload + FIN in one lock hold.

Verification:

- Add a simulated-network test (`kuic::sim` / `moq-tokio` driver sim) checking:
  - Sending a frame through a production `moq-net` publisher send loop emits one `STREAM` frame carrying header + payload, with zero header-only packets.
  - Closing through WebTransport `close_with_capsule` and through `SendStream::poll_write_buf_fin` emits one `STREAM` frame with `FIN` set, with zero lone-FIN frames.
- Run `just ci`.

Public API: additive (`moq_net::transport::poll::SendStream::poll_write_buf_fin` default method). Wire: none.

## Related

- [Finalize kuic 0.1 public API for MoQ](/quest/m2/kuic-api/README.md) - sibling `kuic` 0.1 API cleanup epic in `m2`
- [QUIC connection lock and packet dispatch profile](/quest/m4/perf/quic-lock-contention.md) - profiles `moq-tokio`'s connection `Mutex` contention
- [A runtime-free QUIC driver](/quest/m4/quic-sansio-driver.md) - future shared driver core under `moq-tokio` and `moq-uring`
