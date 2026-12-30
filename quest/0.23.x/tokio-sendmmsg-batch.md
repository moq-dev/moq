# [M] Batch cross-connection UDP sends via sendmmsg in kuic-sock and moq-tokio

## Goal

`kuic_sock::udp::UdpSocketState` exposes a zero-allocation batched send API (`try_send_many` via `sendmmsg` on Linux and Android) with `moq-tokio`'s single-loop I/O driver (built on the unified sans-IO `kuic` driver) as its first in-tree caller, flushing each turn's outgoing transmits across connections at the end of the same pass with no extra flush task or wake latency. `moq-uring` is unchanged (its SQE ring already batches sends across connections into one `io_uring_enter`).

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` follow-up on [moq-dev/moq#9705](https://github.com/moq-dev/moq/issues/9705)):

- ✅ Hold `try_send_many` until [the unified sans-IO kuic driver](/quest/0.23.x/quic-sansio-driver.md) lands so `moq-tokio`'s single-loop driver is the in-tree caller under [moq-dev/moq#8957](https://github.com/moq-dev/moq/pull/8957)'s rule ("publish only what something calls"), and design the best long-term batched send API rather than bolting a flush queue onto today's per-connection-task driver (rejected: publishing `try_send_many` in `kuic-sock` with no in-tree caller; adding an opt-in flush-task queue to the per-connection-task `moq-tokio` driver).

Decided 2026-12-28 (maintainer, `/quest-plan` bench gaps to `0.23.x`): ✅ pull [qmux-kuic-core](/quest/0.23.x/qmux-kuic-core.md) and [quic-sansio-driver](/quest/0.23.x/quic-sansio-driver.md) into `0.23.x` and recreate this quest behind them so `#9705` ships in the `0.23` release line without regressing p50 latency via a flush task (rejected: shipping `try_send_many` on a non-`moq-tokio` caller alone while leaving `quic-sansio-driver` in `0.24`; keeping `#9705` in `0.24`).

### Evidence and prior art from [#9705](https://github.com/moq-dev/moq/issues/9705)

- In `zshenker/moq@040df9948bd110a83463f35cd4bd86245db03373` (measured in [#7660](https://github.com/moq-dev/moq/pull/7660) and [#8184](https://github.com/moq-dev/moq/pull/8184)), batching the per-connection-task `moq-tokio` driver through a per-socket queue and flush task raised p50 latency by ~0.2 to 0.3 ms from the flush yield.
- In a single-loop driver (2,000 connections, 4 endpoints, 1,200 B datagrams every 100 ms, `sendmmsg` batches up to 32), flushing each pass directly cut send syscalls from 4,052 to 363 per 50 ms (-3.5% server CPU with stock ACKs), and from 2,189 to 117 per 50 ms (-14% server CPU, 23.1 ms to 19.9 ms) once ACK-only packets stopped dominating, with zero extra flush wait.

### Guidance

- Design the long-term batched send API on `kuic_sock::udp::UdpSocketState` (e.g. `try_send_many(&self, socket: UdpSockRef<'_>, transmits: &[Transmit<'_>]) -> io::Result<usize>` on Linux/Android, or the cleanest shape that fits `quic-sansio-driver`'s drain loop and [uring-zero-copy-tx](/quest/0.24/relay-fast-path/uring-zero-copy-tx.md)'s later caller-owned TX buffers):
  - One `sendmmsg` of up to `BATCH_SIZE` (e.g. 32) transmits, running each through `prepare_msg` so every transmit keeps its own destination, GSO `segment_size`, ECN, and `src_ip`.
  - Zero per-call heap allocations.
  - Return the count sent; since `sendmmsg` returns an error only when 0 transmits were sent, errors map cleanly to `transmits[0]`, and `EIO`/`EINVAL` falls back through `send` so the GSO halt and `sendmsg_einval` fallback stay intact.
- Wire it into `moq-tokio`'s single-loop per-endpoint I/O pass once [quic-sansio-driver](/quest/0.23.x/quic-sansio-driver.md) lands, draining ready transmits across connections in batches of up to `BATCH_SIZE` until none remain or the socket stops being writable. After a partial send, resume from the first unsent transmit, and on backpressure keep the bounded remainder for the next writable pass. Any other error consumes `transmits[0]`, is charged only to its own connection under the existing `Slot::send_failed` rules, and the batch continues at the next transmit.
- **If the prerequisite spike is dropped** (or lands without a single-loop cross-connection pass in `moq-tokio`), do **not** publish an uncalled `try_send_many` or bolt a flush-task queue onto per-connection tasks. Retire this quest (returning `#9705` to GitHub) or replan it around a different in-tree batched caller.
- Verify with a loopback test (many peers, GSO train, ECN, mid-batch oversized transmit pinning which call reports the error), a micro-bench vs `try_send`, and `just bench-relay BASE` on chat/fanout workloads confirming lower CPU/syscalls with no p50/p99 latency regression.

Public API: additive (`kuic_sock::udp::UdpSocketState` batched send method). Wire: none.

## Required

- [Spike: unified sans-IO QUIC, HTTP/3 WebTransport, and QMux engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - turns `moq-tokio`'s QUIC driver into a single-loop pass that batches outgoing transmits across connections without a flush task

## Closes

- [#9705](https://github.com/moq-dev/moq/issues/9705) - close once the batched send API and its `moq-tokio` caller land

## Related

- [moq-srt playback pacing and GSO](/quest/0.24/srt-playback-pacing-and-gso.md) - sibling UDP pacing/GSO optimization that can layer cross-player `sendmmsg` on top of this API
