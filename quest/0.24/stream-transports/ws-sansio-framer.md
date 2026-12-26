# [L] Replace tungstenite with a sans-IO RFC 6455 framer in qmux

## Goal

Delete `tungstenite` and `tokio-tungstenite` from `qmux`, `moq-tokio`, and `moq-relay`, replacing them with a minimal (~300 LoC) sans-IO RFC 6455 WebSocket framer inside `qmux` (Binary messages, Ping/Pong, Close, client masking/server unmasking, and HTTP/1.1 upgrade handshake via `httparse` + SHA-1/base64) that operates directly on borrowed or worker-pooled buffers, working natively over both `tokio` and `moq-uring` provided-buffer slabs and dropping idle WebSocket read/copy buffer RAM from ~32+ KiB/connection to ~0 KiB when drained.

Non-goals: `permessage-deflate`, WebSocket extensions, HTTP/2 or HTTP/3 WebSockets, or any wire-format change.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ supersede the 2026-12-07 CPU-only deletion of `codec.md` in `stream-transports/README.md`: delete `tungstenite`/`tokio-tungstenite` and write a tiny sans-IO RFC 6455 framer directly in `qmux` rather than forking `tungstenite`, because tungstenite's integration is gross, its internal zero-filled 16 KiB read buffer + 128 KiB `out_buffer` memmove + `Stream`/`Sink` wrapper do not fit `moq-uring` provided-buffer rings, and its 16 KiB read buffer + `WsTransport`'s 16 KiB copy buffer dominate idle WS RAM at 100k connections (rejected: forking `tungstenite`; keeping `tungstenite` indefinitely).

### Verified baseline

- Audited every `tungstenite` reference across `rs/`: QMux uses only Binary messages (1 message = 1 QMux record, capped at `max_record_size`), Ping/Pong, Close, RFC 6455 masking, and `Sec-WebSocket-Accept` derivation (~10 lines of SHA-1 + base64; `httparse` is already in the workspace). Text frames are already a protocol violation (`rs/qmux/src/transport/websocket.rs:220`).
- `rs/qmux/src/ws.rs:27-37` and `rs/qmux/src/transport/websocket.rs:76-84, 134-142`: tungstenite allocates a 16 KiB read buffer up front (`READ_BUFFER`, lowered from 128 KiB in 2026-11) and zero-fills it on every read, and `WsTransport::record()` allocates a second 16 KiB `BytesMut` and copies every received message out so records never pin tungstenite's buffer. Note: the 29-43% micro-bench CPU figure in `stream-transports/README.md:73-78` was measured against tungstenite's old 128 KiB read buffer (2026-10-28), so current post-16 KiB CPU and idle-RAM baselines must be measured fresh first.
- `rs/moq-relay/src/websocket.rs` already handles the server HTTP/1.1 upgrade itself via `hyper::upgrade` and only calls `tungstenite::handshake::derive_accept_key`.

### Approach

1. **Measure current baseline first**: Record current post-16 KiB CPU (`rs/qmux/examples/bench.rs`, `just bench-relay` on `ws`/`wss`) and idle WebSocket RSS/heap per connection (at 1k-10k idle connections) before swapping codecs.
2. **Sans-IO RFC 6455 framer (`rs/qmux/src/ws/codec.rs`)**: Implement frame header encode/decode, continuation reassembly up to `max_record_size`, in-place XOR unmasking (word-wide `u64`/`usize` loop), control frame handling (Ping -> Pong reply, Close handshake), and strict validation (reject Text, reserved RSV bits, unmasked client frames on server, masked server frames on client, oversized frames before buffering).
3. **Minimal HTTP/1.1 upgrade helper**: Implement client/server WebSocket handshake + `Sec-WebSocket-Accept` (using existing `httparse` + `sha1` + `base64`) for `qmux::ws::{Client, Server}` and `moq-tokio`/`moq-relay` tests, removing `tungstenite` and `tokio-tungstenite` from `Cargo.toml`, `rs/qmux`, `rs/moq-tokio`, `rs/moq-relay`, and `rs/workspace-hack`.
4. **Zero-copy / drained-buffer transport integration**: Drive the sans-IO framer over `AsyncRead`/`AsyncWrite` (and future `moq-uring` provided-buffer rings) so unmasking happens in-place with zero `WsTransport::record()` extra copy and empty buffers release/return to a worker pool when idle.
5. **Fuzzing & benchmarks**: Add/retain fuzz coverage for the RFC 6455 framer (`rs/qmux/fuzz`), verify RFC 6455 edge cases (fragmentation, interleaved control frames, malformed UTF-8 close reasons, masking), compare before/after on `rs/qmux/examples/bench.rs`, `just bench-relay` (`ws`/`wss`), and idle WS RSS, plus `just check` and `just test interop --all`.

Public API: none (`qmux`'s public API already exposes no tungstenite types since [moq-dev/moq#8300](https://github.com/moq-dev/moq/pull/8300)). Wire: none.

## Related

- [Measure and cut relay per-connection idle RAM](/quest/0.24/perf/relay-idle-connection-ram.md) - complementary idle RAM reductions for `qmux::Stream`, `kuic::Conn`, and `session::Registry`
