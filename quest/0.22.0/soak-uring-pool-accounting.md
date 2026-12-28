# [S] Account for bounded io_uring buffer pools in soak heap grading

## Goal

`just test soak uring` no longer false-fails the live-heap slope check on legitimate `moq-uring` UDP receive/send buffer pool growth, while keeping the 12 KiB/s live-heap leak threshold and catching real leaks (including the ~21 KiB/s heap leak mutation) and unbounded pool growth.

Non-goals: pre-allocating `moq-uring` pools at ceiling during soak tests, raising the 12 KiB/s `allocated` slope limit, or changing public API or wire behavior.

## Plan

Decided 2026-12-28 (triage, `/quest-import`): ✅ report `moq-uring`'s bounded UDP buffer pool bytes (`rx_pool_bytes + tx_pool_bytes`) on the relay's `SIGUSR1` jemalloc heap line and subtract them from `allocated` when grading live-heap slope in `test/lib/growth.py`, while verifying pool bytes stay bounded (rejected: starting the pool at ceiling during soak, which hides bugs in `grow_rx`/`grow_tx`; raising the 12 KiB/s threshold, which weakens sensitivity against ~21 KiB/s leaks).

### Root cause

- `rs/moq-uring/src/udp.rs:155-158, 305-347`: `moq-uring` grows its UDP receive and send buffer pools lazily in steps up to bounded ceilings (`rx_buffers_max: 256` ≈ 16 MiB, `tx_buffers_max: 512` ≈ 32 MiB). Step growth during the post-warmup soak window adds legitimate live bytes to jemalloc `allocated`.
- `rs/moq-uring/src/metrics.rs:155-157, 219-221`: `Metrics::snapshot()` already tracks exact `rx_pool_bytes` and `tx_pool_bytes` gauges across `grow_rx` and `grow_tx`.
- `rs/moq-relay/src/relay.rs:857-858, 921-926`: the relay already passes `worker_metrics` into `moq_tokio::jemalloc::run_with_workers(...)`, which currently reports only `worker_tasks` (`rs/moq-tokio/src/jemalloc.rs:90-135`), leaving `test/lib/growth.py:39` and `test/soak/run.sh:76` unable to separate bounded pool growth from leaked heap.

### Changes

1. **Emit `pool_bytes` on the relay's `SIGUSR1` heap line**:
   - Extend `moq_tokio::jemalloc::run_with_workers` / `report` (`rs/moq-tokio/src/jemalloc.rs:90-135`, gated behind the private `_relay` feature) to accept and log an optional `pool_bytes` field on the `"jemalloc heap"` line (omitted when not applicable, keeping older log formats valid).
   - In `rs/moq-relay/src/relay.rs:921-926`, sum `rx_pool_bytes + tx_pool_bytes` across `worker_metrics` (via `Metrics::snapshot()` or dedicated `_probe` getters matching `Metrics::tasks()`) and pass it to `run_with_workers`.
2. **Subtract `pool_bytes` in `test/lib/growth.py` and keep pool growth bounded**:
   - Update `HEAP` and `heap_lines` in `test/lib/growth.py:39-47` to parse optional `pool_bytes=(\d+)` (remaining backwards-compatible with binaries that omit it).
   - In `judge`, grade `allocated` on `allocated - pool_bytes` (clamped or erroring on impossible `pool_bytes > allocated`) while keeping `test/soak/run.sh:76`'s `--max allocated=12288` limit unchanged, and ensure `pool_bytes` itself is verified not to grow past the configured pool ceiling (or reported clearly alongside `allocated` in `report.json`).
   - Update `test/soak/README.md:34-43` to document pool-adjusted live-heap grading.
3. **Tests and sensitivity verification**:
   - Add unit tests in `test/lib/growth.test.py` covering step pool growth with flat non-pool heap (passes), steady pool bytes (passes), real non-pool heap leak alongside pool growth (fails), and missing `pool_bytes` backwards compatibility.
   - Verify the ~21 KiB/s heap leak mutation (`test/soak/mutations/`) still fails `just test soak uring` (or replay verification), and run `just check`.

Public API: none (`run_with_workers` is behind private `_relay`). Wire: none.

## Closes

- [#14704](https://github.com/moq-dev/moq/issues/14704)
