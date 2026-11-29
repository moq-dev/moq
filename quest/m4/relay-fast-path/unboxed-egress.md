# [L] Pre-encoded wire group buffers and concrete unboxed relay egress

## Goal

Eliminate redundant per-viewer wire header encoding, mandatory `Transport` trait boxing (`boxed.rs`, `Arc<Listed>`, `Local<T>`), and per-group `GroupServe` / `Writer` / `Billing` / `Box<dyn Any>` allocations on the relay egress hot path for `UringQuic`, `TokioQuic`, and `qmux` (WebSocket/TCP) sessions, collapsing session + erasure cost from ~50k to 66k instructions/frame and 34 to 49 allocations/frame down to ~1.5k to 3k instructions/frame and ~0 to 2 allocations/frame on complete small-group fanout.

Non-goals: removing `Boxable` trait erasure for custom user transports or IETF compatibility paths; changing wire formats or public API.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster): ✅ include `qmux` (WebSocket/TCP) alongside `UringQuic` and `TokioQuic` in the concrete unboxed egress enum, keeping `Boxable` fallback for custom and IETF transports (rejected: QUIC only without `qmux`; `moq-uring` only).

Core design:

1. **Encode once on ingest**: Cache immutable, reference-counted (`Bytes`) wire-framed group/frame body per active `moq-lite` wire version on `Group` (populated lazily on first viewer of that version). Per-viewer egress prepends only its 1 to 3 B `(type, subscribe_id)` varint prefix on the stack instead of re-encoding identical varint headers N times into fresh `Vec<u8>` buffers.
2. **Concrete unboxed relay transport enum**: Replace mandatory `Server::handshake` boxing (`rs/moq-net/src/server.rs:452-457`, `rs/moq-net/src/transport/boxed.rs`, `rs/moq-net/src/transport/open.rs`) on the relay hot path with a concrete dispatch enum (`UringQuic`, `TokioQuic`, `QMux`, `Boxed` fallback). Eliminate the per-open `Box<dyn ErasedSend>`, `Arc<Listed>` mutex, `lines.listing` `HashMap<u64, Weak<Listed>>` insert/remove, and `SendWrapper`-checked `Local<T>` double-boxing on `io_uring` workers.
3. **One-shot group push**: When the fast-path fanout delivers an already-complete group (such as `chat`, audio, or cached GOPs) and the peer's transport has stream and send-window credit, perform `open_uni + write_slices + finish` in one connection borrow without spawning a `GroupServe` task into `kio::Tasks`, allocating `Box<Objects>`, `Box<Billing<Offset>>`, or boxing stream offsets via `Box<dyn Any>`. Fall back cleanly to `GroupServe` whenever a group is still streaming or hits transport backpressure/reset accounting (`RESET_STREAM_AT` reliable size tracking).

Acceptance:

- Before/after `just bench-fanout`, `just bench-profile instructions`, and `just bench-profile heap` across `quic`, `ws`, `wss`, `tcp`, and `tls` (`chat`, `fanout`, `video`), plus `SESSION_ALLOCS=1` (`rs/moq-net` / `rs/moq-relay` session benches) and `just test interop --all`.
- Target: erase the ~100k `model` -> `session` gap in `bench-fanout`, drop steady-state heap allocations per delivered frame from 34 to 49 down to <=2 on complete groups, and cut session CPU across both QUIC and `qmux`.

Public API: none (or internal-only workspace hooks between `moq-net`, `moq-tokio`, `moq-uring`, `qmux`, and `moq-relay`). Wire: none.

## Required

- [Lock-free SPMC fanout ring and live-edge fast path](/quest/m4/relay-fast-path/spmc-fanout.md) - feeds complete live groups directly into the concrete egress path

## Related

- [The relay allocates less per delivered frame](/quest/m4/perf/relay-allocs.md) - earlier allocation profile that identified `boxed.rs` / `ErasedRecv::poll_lease` churn
- [Stream transports](/quest/m4/stream-transports/README.md) - complementary `qmux` / `io_uring` TCP and WebSocket work
- [Shared group serving and ingest](/quest/m4/shared-serve.md) - deduplicates `lite`/`ietf` serving logic
