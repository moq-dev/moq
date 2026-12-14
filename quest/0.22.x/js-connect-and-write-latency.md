# [S] Cut JS WebSocket fallback delay, serialized getStats(), and uncoalesced stream writes

## Goal

`@moq/net` lowers its WebSocket fallback head start from 500 ms to 200 ms (matching Rust), preloads `@moq/qmux` during the dial race, retains `websocketWon` across reconnects with a short TTL, lowers `WEBSOCKET_REDIAL` from 10 s to 2-3 s, eliminates the duplicate serialized `WebTransport.getStats()` IPC calls before `negotiate()`/`SETUP`, and coalesces `GROUP` header writes and small frame header+payload writes into single `WritableStream.write()` calls.

Non-goals: changing wire formats, public `@moq/net` APIs, or `js/qmux` internals (credit replenishment and `sendBufferSize` live in `/quest/m4/js-qmux-perf.md`).

## Plan

Decided 2026-12-06 (maintainer, `/quest-plan` of the latency audit): ✅ tune JS WebSocket fallback (200 ms head start, preload `@moq/qmux`, TTL-cache `websocketWon`, 2-3 s redial) alongside fixing `js/qmux` credit (1/8) and `sendBufferSize`, plus removing duplicate `getStats()` IPC and coalescing JS stream writes (rejected: fixing QMux credit/buffer/preload only while keeping 500 ms delay and 10 s redial; skipping JS fallback and QMux tuning).

Items in `js/net`:
1. **WebSocket fallback race & redial (`js/net/src/connection/connect.ts:45, 52, 57, 383, 585-588, 996-1034`)**:
   - Lower `DEFAULT_WEBSOCKET_DELAY` from `500 ms` to `200 ms` (matching `rs/moq-tokio/src/websocket.rs:353`), and split `WEBTRANSPORT_HEDGE` (`connect.ts:52`) into its own independent `500 ms` constant so lowering the WebSocket head start does not trigger a hedged second WebTransport handshake at `200 ms` for every viewer above ~100 ms RTT.
   - Kick off `import("@moq/qmux")` concurrently before the head-start timer expires (e.g. immediately when dialing without `websocketWon`, or via a shared preload promise) so cold chunk fetch/parse does not stack on top of the head start.
   - Retain `websocketWon` per `hostname:port` with a TTL (e.g. 5-10 minutes) instead of deleting it as soon as the session closes (`connect.ts:585-588`), while still clearing it whenever WebTransport wins a race or fallback probe.
   - Lower `WEBSOCKET_REDIAL` from `10_000 ms` to `2_000-3_000 ms` (keeping doubling up to `DEFAULT_TIMEOUT = 30s`).
2. **Remove serialized double `getStats()` IPC (`js/net/src/connection/connect.ts:704`, `js/net/src/connection/stats.ts:123-132`, `js/net/src/lite/connection.ts:487`)**: Today `connectTransport` awaits `inspect(session)` (`quic.getStats()`) before calling `negotiate()`, and `Lite.Connection` calls `probeLevel()` (`quic.getStats()` a second time) before sending client `SETUP`. Reuse the initial `TransportStats` sample from `inspect()` (having `probeLevel()` wait on or reuse that single `inspect()` result so Safari's stub detection in `stats.ts` stays intact) and overlap `inspect()` with `negotiate()` for ALPN-negotiated lite sessions so neither blocks opening streams.
3. **Coalesce JS stream writes (`js/net/src/lite/publisher.ts:3190-3193, 3302-3306`, `js/net/src/stream.ts:888-900`)**: Encode `DataType.Group` + `GroupMessage` into one `Uint8Array` (1 `write()` instead of 4-5 sequential awaits), and concatenate frame header + payload into one `Uint8Array` for small payloads (e.g. `<= 16 KiB` or `<= 64 KiB`), halving Web Streams / browser IPC hops for 50 fps audio and small frames.

Verify with deterministic unit tests covering WS headstart/TTL/redial timing, single `getStats()` invocation during setup, and single-write framing assertions on a recording writer, plus before/after microbenchmarks.

Public API: none. Wire: none.

## Related

- [Batch frames and cut hot-path allocations in js/qmux](/quest/m4/js-qmux-perf.md) - lowers `js/qmux` credit replenishment to 1/8 and raises `DEFAULT_SEND_BUFFER_SIZE`
- [Safari WebTransport returns when WebKit refills its windows](/quest/parked/safari-webtransport.md) - removes Safari's forced WebSocket path once WebKit bug 319818 ships
