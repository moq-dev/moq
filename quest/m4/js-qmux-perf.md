# [S] Batch frames and cut hot-path allocations in js/qmux

## Goal

`js/qmux` packs multiple frames per QMux record on `qmux-01/02`, removes per-frame send/receive allocations and redundant copies, replaces O(N) scheduling and datagram dequeue operations with O(1) structures, and drops the redundant `TransformStream` wrapper on native `WebSocketStream`, verified with before/after benchmarks in `js/qmux/bench/` and no wire or public API breaks.

Boundaries and non-goals: pure TypeScript optimizations inside `js/qmux`; no wire breaks, no WASM compilation of `js/qmux`.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the QMux audit): ✅ Confirm full scope including `js/qmux` perf (rejected: Correctness and web-transport ports only; Correctness and consolidation, skip perf; Drop). Joins `m4` (behind the release cut) as optimization work with no blocking release consumer.

Work items (report before/after `js/qmux/bench/` numbers):

1. **Multi-frame record batching (`scheduler.ts:383-433`, `frame.ts`)**: Pack queued control frames (`MAX_DATA`, `MAX_STREAM_DATA`) and small `STREAM` frames, `FIN` included, into one QMux record up to the peer's `max_record_size` on `qmux-01/02`, avoiding a separate WebSocket frame, 4-byte browser mask, and TLS record per frame. A `FIN` stays a stream frame picked by `#pickStream`, keeping its `sendOrder`, `dropStream` cancellation, and per-frame resolve/reject (found re-reviewing [moq-dev/moq#9730](https://github.com/moq-dev/moq/pull/9730)).
2. **Cut per-frame allocations and copies (`frame.ts:305-493, 698`)**: Encode each queued record into one allocation it owns (header plus payload) instead of a fresh `ArrayBuffer` + 4 `DataView`s per `STREAM` frame; a shared scratch buffer would overwrite frames the scheduler and `BacklogSink` still hold, so any pool takes a buffer back only after its write settles, tested with several streams queuing at once (found re-reviewing [moq-dev/moq#9730](https://github.com/moq-dev/moq/pull/9730)); and skip unconditional `own()` payload copies on inbound frames when a slice does not pin a large backing buffer.
3. **O(1) scheduling and datagrams (`scheduler.ts`)**: Replace the O(N) ready-stream scan in `#pickStream` and `Array.shift()` on `#datagrams` with O(1) structures (priority bucket/heap or queue + ring buffer).
4. **Drop redundant native `WebSocketStream` receive `TransformStream`**: Remove the `event.readable.pipeThrough(new TransformStream(...))` wrapper in `web-socket-stream.ts:365-371` by using an internal transport type for `Session` (keeping exported `WebSocketStreamLike` / `WebSocketStreamOpenEvent` types unchanged) and relying on the `ArrayBuffer` normalization already performed in `js/qmux/src/session.ts` (noted in `audit-perf.md:113`).
5. **Credit replenishment threshold & upload send-buffer cap** (added 2026-12-06, maintainer, `/quest-plan` of the latency audit: ✅ tune WS fallback and fix `js/qmux` credit and `sendBufferSize`, rejected: skipping QMux credit/buffer tuning):
   - Replenish `MAX_DATA` and `MAX_STREAM_DATA` in `js/qmux/src/credit.ts:16-20, 259` once the grantable increase (newly consumed bytes) reaches `window / 8` (i.e. remaining credit `<= 7/8` of `window`, matching `kuic`'s `diff >= threshold` in `rs/kuic/src/connection/streams/recv.rs:299`, rather than waiting until half the window is consumed), so high-BDP paths do not stall mid-flight.
   - Benchmark `DEFAULT_SEND_BUFFER_SIZE` (`64 KiB` local `WebSocket.bufferedAmount` high-water mark in `js/qmux/src/session.ts:544`) for Safari/WebSocket upload throughput vs `sendOrder` preemption latency under bufferbloat, and raise it (e.g. to `256 KiB`-`1 MiB`, or pass a tuned default from `js/net/src/connection/connect.ts:630-642`) only if measurements show the current `64 KiB` threshold limits upload throughput.

Public API: none. Wire: none (multi-frame records and credit cadence are standard `qmux-01/02`).

## Related

- [Cut JS WebSocket fallback delay, serialized getStats(), and uncoalesced stream writes](/quest/0.22.x/js-connect-and-write-latency.md) - companion JS connection startup and stream write latency work
