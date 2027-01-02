# [L] Replace tungstenite with a native Rattle sans-IO RFC 6455 framer in qmux

## Goal

Delete `tungstenite` and `tokio-tungstenite` from `qmux`, `moq-tokio`, and `moq-relay`, replacing them with a minimal proven `#![never_panics]` `#![total]` native Rattle sans-IO RFC 6455 WebSocket framer (`rattle/ws_framer` or a `ws` module inside `rattle/qmux`, emitted to Rust via `mir2rs` alongside [rattle-qmux](/quest/0.23.x/rattle-qmux/README.md) - covering Binary messages, Ping/Pong, Close, client masking/server unmasking, and HTTP/1.1 upgrade key/header framing) that operates directly on borrowed or worker-pooled buffers, working natively over both `tokio` and `moq-uring` / native Rattle provided-buffer slabs and dropping idle WebSocket read/copy buffer RAM from ~32+ KiB/connection to ~0 KiB when drained.

Non-goals: `permessage-deflate`, WebSocket extensions, HTTP/2 or HTTP/3 WebSockets, writing a new hand-written Rust RFC 6455 parser instead of Rattle, or any wire-format change.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ supersede the 2026-12-07 CPU-only deletion of `codec.md` in `stream-transports/README.md` and delete `tungstenite`/`tokio-tungstenite` (rejected: forking `tungstenite`; keeping `tungstenite` indefinitely).

Updated 2027-01-01 (maintainer, `/quest-plan` full off-Rust Rattle/snek roadmap): ✅ write the new sans-IO RFC 6455 framer directly in native Rattle (inside `rattle/qmux` or sibling `rattle/ws_framer`, moving to `moq-dev/kuic` with `rattle/qmux` per `moq-dev/moq#15199` / [moq-dev/web-transport#752](https://github.com/moq-dev/web-transport/issues/752)) rather than writing new hand-written Rust protocol framing in `rs/qmux/src/ws/codec.rs` (rejected: hand-written Rust framer requiring a second rewrite into Rattle).

### Verified baseline

- Audited every `tungstenite` reference across `rs/`: QMux uses only Binary messages (1 message = 1 QMux record, capped at `max_record_size`), Ping/Pong, Close, RFC 6455 masking, and `Sec-WebSocket-Accept` derivation (~10 lines of SHA-1 + base64; `httparse` is already in the workspace). Text frames are already a protocol violation (`rs/qmux/src/transport/websocket.rs:220`).
- `rs/qmux/src/ws.rs:27-37` and `rs/qmux/src/transport/websocket.rs:76-84, 134-142`: tungstenite allocates a 16 KiB read buffer up front (`READ_BUFFER`, lowered from 128 KiB in 2026-11) and zero-fills it on every read, and `WsTransport::record()` allocates a second 16 KiB `BytesMut` and copies every received message out so records never pin tungstenite's buffer. Note: the 29-43% micro-bench CPU figure in `stream-transports/README.md:73-78` was measured against tungstenite's old 128 KiB read buffer (2026-10-28), so current post-16 KiB CPU and idle-RAM baselines must be measured fresh first.
- `rs/moq-relay/src/websocket.rs` already handles the server HTTP/1.1 upgrade itself via `hyper::upgrade` and only calls `tungstenite::handshake::derive_accept_key`.

### Approach

1. **Measure current baseline first**: Record current post-16 KiB CPU (`rs/qmux/examples/bench.rs`, `just bench-relay` on `ws`/`wss`) and idle WebSocket RSS/heap per connection (at 1k-10k idle connections) before swapping codecs.
2. **Native Rattle sans-IO RFC 6455 framer (`rattle/qmux` or `rattle/ws_framer`)**: Implement and prove in 64-bit Rattle MIR (`#![never_panics]`, `#![total]`): frame header encode/decode, continuation reassembly up to `max_record_size`, in-place XOR unmasking (word-wide `u64`/`usize` loop), control frame handling (Ping -> Pong reply, Close handshake), and strict validation (reject Text, reserved RSV bits, unmasked client frames on server, masked server frames on client, oversized frames before buffering). Emit via `snek`/`mir2rs` alongside `rattle/qmux` and upload MIR via `snek upload`.
3. **Minimal HTTP/1.1 upgrade helper**: Implement client/server WebSocket handshake + `Sec-WebSocket-Accept` (in Rattle or minimal handshake glue until `kixel-ai/snek#953`'s native Rattle HTTP/WS lands) for `qmux::ws::{Client, Server}` and `moq-tokio`/`moq-relay` tests, removing `tungstenite` and `tokio-tungstenite` from `Cargo.toml`, `rs/qmux`, `rs/moq-tokio`, `rs/moq-relay`, and `rs/workspace-hack`.
4. **Zero-copy / drained-buffer transport integration**: Drive the Rattle sans-IO framer over `AsyncRead`/`AsyncWrite` (and `moq-uring` / native Rattle provided-buffer rings) so unmasking happens in-place with zero `WsTransport::record()` extra copy and empty buffers release/return to a worker pool when idle.
5. **Fuzzing & benchmarks**: Add/retain fuzz coverage for the RFC 6455 framer (`rs/qmux/fuzz`), verify RFC 6455 edge cases (fragmentation, interleaved control frames, malformed UTF-8 close reasons, masking), document the proven-vs-tested trust boundary (64-bit MIR proven; `mir2rs` and transport I/O tested), compare before/after on `rs/qmux/examples/bench.rs`, `just bench-relay` (`ws`/`wss`), and idle WS RSS, plus `snek prove --check`, `just check`, and `just test interop --changed origin/main`.

Public API: none (`qmux`'s public API already exposes no tungstenite types since [moq-dev/moq#8300](https://github.com/moq-dev/moq/pull/8300)). Wire: none.

## Required

- [Consolidate QMux onto a single-source Rattle core](/quest/0.23.x/rattle-qmux/README.md) - establishes `rattle/qmux` and its `mir2rs` build/materialization wiring that the Rattle RFC 6455 framer pairs with

## Related

- [Measure and cut relay per-connection idle RAM](/quest/0.23.x/relay-idle-connection-ram.md) - complementary idle RAM reductions for `qmux::Stream`, `kuic::Conn`, and `session::Registry`

## Hosts

- linux - `snek prove --check` and MIR upload check run on Linux (`x86_64` or `aarch64`)
- x86_64
- aarch64
