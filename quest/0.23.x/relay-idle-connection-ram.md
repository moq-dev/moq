# [M] Measure and cut relay per-connection idle RAM

## Goal

Establish a repeatable idle-connection RSS/heap measurement for `moq-relay` across QUIC, TCP/TLS, and WebSocket (1k–10k idle viewers) and cut steady-state per-connection RAM by 5–10× by: (1) returning drained `qmux::Stream` read/write buffers to a worker-shared pool instead of holding up to 64 KiB/connection when idle, (2) splitting cold and handshake-only fields out of inline `kuic::Conn<One>`, and (3) compacting `moq-relay::session::Registry` to drop per-connection cloned `moq_auth::Request` allocations, per-session `Notify` arcs, and global-mutex linear scans.

Non-goals: replacing `tungstenite` (owned by [Replace tungstenite with a sans-IO RFC 6455 framer in qmux](/quest/0.24/stream-transports/ws-sansio-framer.md)); slab-pooling active QUIC streams (owned by [Slab-pooled QUIC streams and O(1) scheduler in kuic](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md)); wire or public API changes.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ measure idle per-connection RAM first and attack the three remaining non-tungstenite RAM holders (`qmux::Stream` idle buffers, inline `kuic::Conn<One>` cold/handshake state, and `moq-relay::session::Registry`) in parallel with replacing `tungstenite` in `ws-sansio-framer.md`.

### Traced baseline

- `rs/qmux/src/transport/stream.rs:19-20, 41-55, 178`: Every TCP/TLS QMux connection retains a `read: BytesMut` (16 KiB+) and a `write: Vec<u8>` grown up to `WRITE_BUFFER = 64 KiB` (`write.clear()` on flush retains full heap capacity forever while idle), on top of `tokio_rustls` TLS buffers (~32 KiB).
- `rs/kuic/src/connection/mod.rs:175-305` and `rs/kuic/src/connection/paths.rs:115-120`: `Conn<One>` sits inline in `Connection` and permanently retains post-handshake and rarely-used fields: `handshake_cid`, `rem_handshake_cid`, `orig_rem_cid`, `initial_dst_cid`, `retry_src_cid`, `early_1rtt: Vec`, `undecryptable: Vec`, `StdRng`, `BandwidthProbe`, `acked: Vec`, `QlogSink`, and `PathData::recovery_metrics` (qlog snapshot allocated even when qlog is off).
- `rs/moq-relay/src/session.rs:28-72, 173-205`: `Registry` allocates a `Box<Entry>` + `Arc<AtomicU64>` + `Arc<tokio::sync::Notify>` + full cloned `moq_auth::Request` (path, query, strings, headers) per connection behind one global `Arc<Mutex<Sessions>>` linearly scanned under that lock on `list()` and `revalidate()`.

### Approach

1. **Measure idle baseline first**: Add or extend a repeatable idle-connection RSS + heap measurement (extending `bench/workloads/idle.toml` / `rs/moq-relay/benches/session.rs` across QUIC, TLS/TCP, and WSS at 1k–10k idle connections) and attribute KiB/connection by layer (`kuic`, `rustls`, `qmux`, `moq-net`, `moq-relay`).
2. **Pool drained `qmux::Stream` buffers**: Release or return empty `Stream::write` and `Stream::read` buffers to a small bounded worker/thread pool once drained (shrinking idle capacity to 0 B per idle stream instead of permanently pinning 16–80 KiB/connection).
3. **Slim `kuic::Conn<One>`**: Move handshake-only fields into `Option<Box<Handshake>>` freed once the handshake completes (mirroring `PacketSpaces::end_handshake`), and move cold/opt-in fields (`QlogSink` + `RecoveryMetrics`, `receive_timestamps`, migration/MTUD extras) into `Option<Box<Cold>>` allocated only when enabled. Verify zero hot-path instruction regression on `kuic` landing-count benches (`just bench-kuic`).
4. **Compact `moq-relay::session::Registry`**: Intern/compact stored auth filter fields instead of retaining a full cloned `moq_auth::Request`, replace per-session `Arc<Notify>` + `Arc<AtomicU64>` with a sharded wait-free generation/slab registry, and avoid holding one global mutex across full-table scans.
5. **Verify**: Record before/after KiB/idle-connection across QUIC, TLS/TCP, and WSS, check `just bench-kuic` and `just check`.

Public API: none. Wire: none.

## Related

- [moq-dev/moq#10327](https://github.com/moq-dev/moq/issues/10327) - open post-redesign session-join CPU tracker; record join CPU alongside idle RAM when measuring 1k-10k viewers on the native Rattle engine

- [Replace tungstenite with a sans-IO RFC 6455 framer in qmux](/quest/0.24/stream-transports/ws-sansio-framer.md) - eliminates tungstenite's 16 KiB + `WsTransport`'s 16 KiB per-connection WebSocket buffers
- [Slab-pooled QUIC streams and O(1) scheduler in kuic](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md) - active-stream slab pooling in `kuic`
- [Concrete 1-RTT AEAD cipher enum in kuic](/quest/0.23.x/relay-fast-path/kuic-concrete-cipher.md) - concrete AEAD cipher enum in `kuic`
