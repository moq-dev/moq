# [L] Pre-encoded wire group buffers and concrete unboxed relay egress

## Goal

Eliminate redundant per-viewer wire header encoding, mandatory `Transport` trait boxing (`boxed.rs`, `Arc<Listed>`, `Local<T>`), and per-group `GroupServe` / `Writer` / `Billing` / `Box<dyn Any>` allocations on the relay egress hot path for `UringQuic`, `TokioQuic`, and `qmux` (WebSocket/TCP) sessions, collapsing session + erasure cost from ~50k to 66k instructions/frame and 34 to 49 allocations/frame down to ~1.5k to 3k instructions/frame and ~0 to 2 allocations/frame on complete small-group fanout.

Non-goals: removing `Boxable` trait erasure for custom user transports or IETF compatibility paths; changing wire formats or public API.

## Plan

Decided 2026-11-28 (maintainer, `/quest-plan` 100x faster): ✅ include `qmux` (WebSocket/TCP) alongside `UringQuic` and `TokioQuic` in the concrete unboxed egress enum, keeping `Boxable` fallback for custom and IETF transports (rejected: QUIC only without `qmux`; `moq-uring` only).

Core design:

1. **Encode once in the session/egress layer (plain payload subscriptions only, bounded lifetime)**: Hold a bounded per-group immutable, reference-counted (`Bytes`) wire-framed group/frame body cache in the session/egress layer (`moq-wire` or `moq-relay`, keyed by `(group identity, wire version)` rather than on `moq_net::Group`, so the data model stays free of wire encoding and aligns cleanly with [moq-wire](/quest/0.23/moq-wire-crate.md)). Restrict this shared-buffer fast path strictly to plain whole-group **payload** subscriptions: keep `lite-07` `Meta` (headers-only) subscriptions and subscriptions that negotiated the `ietf` object-records extension on `GroupServe` (or include the negotiated record mode in the cache key) so subscribers with different wire bodies never share the wrong bytes. Bound the egress cache's memory with an explicit byte budget (or charge it to the relay's cache pool) and release cached entries whenever the corresponding groups are evicted from the model cache (or once the track closes), so encoded `Bytes` never grow with stream duration. Per-viewer egress prepends only its varint-encoded `(type, subscribe_id)` prefix on the stack instead of re-encoding identical varint headers N times into fresh `Vec<u8>` buffers.
2. **Monomorphized session path with concrete dispatch enum in `moq-relay`**: Because `moq-tokio`, `moq-uring`, and `qmux` all depend on `moq-net` (and will depend on `moq-wire`), neither `moq-net` nor `moq-wire` can name their concrete connection types without a Cargo cycle. Expose a generic/monomorphized `Session<T: Transport>` (or concrete egress hook) in `moq-net`/`moq-wire`, define the concrete dispatch enum (`UringQuic`, `TokioQuic`, `QMux`, `Boxed` fallback) up in `moq-relay`, and keep `Boxable` (`boxed.rs`) as the erased fallback for custom and IETF transports. This eliminates the per-open `Box<dyn ErasedSend>`, `Arc<Listed>` mutex, `lines.listing` `HashMap<u64, Weak<Listed>>` insert/remove, and `SendWrapper`-checked `Local<T>` double-boxing on relay workers.
3. **One-shot group push**: When the fast-path fanout delivers an already-complete whole-group payload (such as `chat`, audio, or cached GOPs) and the peer's transport has stream and send-window credit, perform `open_uni + write_slices + finish` in one connection borrow without spawning a `GroupServe` task into `kio::Tasks`, allocating `Box<Objects>`, `Box<Billing<Offset>>`, or boxing stream offsets via `Box<dyn Any>`. Start on `GroupServe` for a group still streaming or a `Meta` subscription. QUIC's send path can accept a short write even after a stream opens. If the fast path falls back after an open, hand over the existing stream and write offset, including any reliable reset offset (`RESET_STREAM_AT`). Test stream credit exhaustion and a short write followed by backpressure, checking that each group is opened and accounted for once.

Acceptance:

- Measure concrete unboxed transports with paired real-relay profiles (`just bench-profile instructions`, `just bench-profile heap`, and `just bench-relay` across `quic`, `ws`, `wss`, `tcp`, and `tls` on `chat`, `fanout`, and `video`), plus the `alloc_count` swole reports for the `rs/moq-net` and `rs/moq-relay` session benches (`just bench <base> -- -p moq-net --features _fuzz --bench session` and `just bench <base> -- -p moq-relay --features test-support --bench session`, on x86-64 Linux or macOS, where swole counts allocations) and `just test interop --all`. Keep `just bench-fanout` (`transport::memory`, which exercises the boxed fallback) as a fallback regression check rather than the unboxed measurement.
- Target: drop steady-state heap allocations per delivered frame from 34 to 49 down to <=2 on complete payload groups, and cut session + erasure CPU from ~50k to 66k down to ~1.5k to 3k instructions/frame across QUIC and `qmux`.

Public API: none (internal workspace hooks between `moq-net`/`moq-wire`, `moq-tokio`, `moq-uring`, `qmux`, and `moq-relay`). Wire: none.

## Required

- [Writer-side single-TrackLog failover and lock-free SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - feeds complete live groups directly into the concrete egress path

## Related

- [Unified sans-IO QUIC, HTTP/3 WebTransport, and QMux engine in kuic](/quest/0.24/quic-sansio-driver.md) - puts the shared sans-IO transport core in `rs/kuic` below `moq-tokio`/`moq-uring`, enabling concrete egress without driver duplication or Cargo cycles
- [Move wire protocols and sessions out of moq-net into moq-wire](/quest/0.23/moq-wire-crate.md) - keeps wire encoding and the per-group encoded-bytes cache out of `moq-net`'s data model
- [Stream transports](/quest/0.24/stream-transports/README.md) - complementary `qmux` / `io_uring` TCP and WebSocket work
