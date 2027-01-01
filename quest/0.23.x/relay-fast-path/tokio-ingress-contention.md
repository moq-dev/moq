# [S] Evaluate moq-tokio ingress batching and mutex contention while preserving datagram bounds

## Goal

Profile `rs/moq-tokio`'s QUIC ingress connection mutex and event dispatch under GRO/batching and evaluate batched `read_datagrams` / batch dispatch optimizations, unconditionally preserving the per-connection ingress datagram bound so one stalled or flooded peer can never block control events or a shared socket.

Non-goals: weakening or dropping the per-connection datagram safety bound; modifying `moq-uring` ([uring-zero-copy-tx.md](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md)); or changing `moq-tokio` public APIs or QUIC wire behavior.

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `[XL]` `quic-engine.md` (originally absorbed 2026-12-07 from deleted `quic-lock-contention` and `quic-io-boundary`) so `moq-tokio` ingress evaluation runs independently of `kuic` and `moq-uring` rewrites.

Steps:
- **Safety bound (exempt from any measurable-win drop rule):** preserve the [per-connection datagram bound](https://github.com/moq-dev/moq/pull/11540#issuecomment-7714370910) in `rs/moq-tokio/src/quic/driver/events.rs`. Excess datagrams drop locally and control events always get through. Evaluate batch dispatch or backpressure against that baseline without letting one stalled peer block the shared socket.
- Profile `moq-tokio`'s connection mutex under GRO/batching and evaluate whether quinn's batched `read_datagrams` (`2697de1e`) pays off (dropping any pure perf sub-change that shows no measurable win on `just bench-profile instructions` / `just bench-runtime` `tokio-workers` and `tokio-shared`).
- Verify with `just rs quic-sim`, `just bench-runtime`, and `just check`.

Public API: none. Wire: none.

## Related

- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - parent performance epic
- [kuic has every quinn fix it needs](/quest/0.24/vendor-sync/quinn.md) - references quinn's batched `read_datagrams` (`2697de1e`)
- [Zero-copy RX and worker-fused TX in moq-uring](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md) - parallel `io_uring` driver optimization
