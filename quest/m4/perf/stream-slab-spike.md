# [M] Spike: split append-only StreamSlab vs frame/segment.rs and packed small-frame blocks

## Goal

A measured verdict on whether replacing `moq-net`'s `frame/segment.rs` and `COPY_WHOLE` path with a split append-only `StreamSlab` or packed small-frame blocks meaningfully improves retained heap, cross-core refcount contention, or relay throughput once the [relay fast-path spike](/quest/0.22.x/relay-fast-path-spike.md) settles the fanout direction. The spike is a draft PR that never merges: it compares all three storage designs on `backing`, `evicted`, and relay `chat`/`fanout`, checks lone-live-frame slab pinning, and delivers a clear keep/drop recommendation with numbers.

Non-goals: changing public `Bytes` APIs (`Frame::payload` at `rs/moq-net/src/model/frame.rs:88-93`, `Consumer::poll_read_chunk` at `rs/moq-net/src/model/frame.rs:1739`); introducing `crossbeam-epoch`; discarding the Verus proof on `frame/segment.rs` ([moq-dev/moq#12616](https://github.com/moq-dev/moq/pull/12616)) before benchmark numbers prove a clear win.

## Plan

Decided 2026-12-22 (maintainer, `/quest-import` triage): ✅ plan `#13170` as a separate bench-gated spike in `m4` waiting on [relay-fast-path-spike](/quest/0.22.x/relay-fast-path-spike.md) (claimed by [moq-dev/moq#13172](https://github.com/moq-dev/moq/pull/13172)) to settle its verdict (rejected: closing `#13170` and folding only a small-frame candidate into `recv-backing-pinning.md`; closing outright).

Verified baseline facts on `main` (ground the comparison in what the code actually does):

- **Whole vs chunked frames:** Whole-frame writes install `FrameStorage::Shared(Payload::Whole(bytes))` directly (`rs/moq-net/src/model/frame/write.rs:157`) with zero extra copies and no `Segment`. The double-`Arc` (`Arc<Segment>` inside `Filled` wrapped in `Bytes::from_owner`) behind `Mutex<Option<Bytes>>` (`FrameStorage::Fixed` at `rs/moq-net/src/model/frame.rs:790-793`, `FrameStorage::Growing` at line 796, and `rs/moq-net/src/model/frame/segment.rs:16,58,159,185-204,264-267`) applies only to chunked writes.
- **Safe-mode storage:** Without `feature = "unsafe"`, `rs/moq-net/src/model/frame/safe.rs:32-39` (landed in [moq-dev/moq#11928](https://github.com/moq-dev/moq/pull/11928)) copies only on unfinished reads of the requested range (`Open::slice`) and seals via `Bytes::from(self.0)` without copying.
- **Receive-buffer retention:** `COPY_WHOLE = 2 * 1024` (`rs/moq-net/src/coding/reader.rs:230,631`) already copies whole frames `<= 2 KiB` out of the receive buffer, and chunked (multi-packet) frames already copy into owned storage via `FrameBuf::write_authorized` -> `FrameContent::append_suffix` (`rs/moq-net/src/model/frame/write.rs:192-210`, `rs/moq-net/src/model/frame/publish.rs:149-205`), releasing receive allocations immediately. On `main`, receive allocations are retained only by whole frames larger than `COPY_WHOLE` (`> 2 KiB`, installed zero-copy as `FrameStorage::Shared`), plus a separate benchmark bug in `rs/moq-net/benches/backing.rs:306-318` where each group's first frame bypasses `GroupRecv`/`poll_read_frame` and calls `first.write(chunk)` directly.
- **Public and transport `Bytes` boundary:** `Frame::payload` (`rs/moq-net/src/model/frame.rs:93`), `Consumer::poll_read_chunk` (`rs/moq-net/src/model/frame.rs:1739`), and `kuic`'s `SendBuffer` (`rs/kuic/src/connection/send_buffer.rs:76-80,91-95`, storing `Segment { offset, data: Bytes }` until QUIC ACK) all operate on `Bytes`. A `SliceRef` inside `moq-net` still converts to or wraps `Bytes` at those boundaries unless coordinated with [Slab-pooled zero-copy kuic](/quest/0.24/relay-fast-path/quic-engine.md).
- **Verification and reclamation constraints:** `rs/moq-net/src/model/frame/segment.rs` and `frame/write.rs` carry a merged Verus proof ([moq-dev/moq#12616](https://github.com/moq-dev/moq/pull/12616)), and [Delete deprecated kio::log and crossbeam-epoch](/quest/0.23/delete-kio-log.md) removes `crossbeam-epoch` from the workspace, so any slab design must reclaim without `crossbeam-epoch`.

What to prototype and measure:

1. If [Fix COPY_WHOLE spanning-chunk and first-frame recv64k heap pinning](/quest/m4/perf/recv-backing-pinning.md) has not landed yet, fix `rs/moq-net/benches/backing.rs:306-318` first so each group's first frame goes through `GroupRecv` instead of bypassing `poll_read_frame`.
2. Benchmark three storage candidates head-to-head against `main` (and account for the frame-storage interface settled by [relay-fast-path-spike](/quest/0.22.x/relay-fast-path-spike.md); because that spike lands only its verdict and plan updates while the SPMC ring code lands later in [SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md), note whether `spmc-fanout` is already on `main` when measuring `chat`/`fanout` and whether any win holds under the ring's storage layout):
   - Current `rs/moq-net/src/model/frame/segment.rs` + `COPY_WHOLE` baseline.
   - Packed small-frame blocks (reclaimed without `crossbeam-epoch`, e.g. per-block refcount or shard-local reclamation) while keeping `frame/segment.rs` for large chunked frames.
   - Split append-only `StreamSlab` + compact `SliceRef` for both small and chunked frames.
3. Measure retained heap (`retained_bytes` per cached payload byte), actual cross-core refcount contention, and throughput across track counts, bitrates, and receive backings (`exact`, `datagram`, `recv64k`):
   - `cargo bench -p moq-net --features _fuzz --bench backing` (`backing` and `evicted` at `rs/moq-net/benches/backing.rs:409,417`)
   - Relay `chat` and `fanout` via `just bench-profile instructions` and `just bench-profile lock`.
4. Explicitly stress-test slab pinning: verify whether a lone live small frame (such as selective video eviction leaving audio frames, or a retained metadata/control frame) pins an entire slab and regresses `evicted` retained heap relative to `COPY_WHOLE`.
5. Publish a clear keep/drop verdict with numbers in the PR summary (closing `#13170`), weighing measured gains against the cost of re-proving or replacing `#12616`'s Verus proof and integrating across `kuic`'s `Bytes` boundary. If the verdict is keep, file a follow-up GitHub issue for the winning implementation.

Public API: none (spike). Wire: none.

## Required

- [Spike: lock-free SPMC fanout ring and live-edge fast path](/quest/0.22.x/relay-fast-path-spike.md) - settles the fast-path fanout verdict and whether overlapping `m4/perf/` storage work survives (claimed by [moq-dev/moq#13172](https://github.com/moq-dev/moq/pull/13172))

## Closes

- [#13170](https://github.com/moq-dev/moq/issues/13170)

## Related

- [Fix COPY_WHOLE spanning-chunk and first-frame recv64k heap pinning](/quest/m4/perf/recv-backing-pinning.md) - fixes `benches/backing.rs`'s first-frame bypass
- [Delete deprecated kio::log and crossbeam-epoch](/quest/0.23/delete-kio-log.md) - removes `crossbeam-epoch`, ruling out epoch-based slab reclamation
- [SPMC fanout](/quest/0.24/relay-fast-path/spmc-fanout.md) - implements the lock-free fanout ring if the spike succeeds
- [Slab-pooled zero-copy kuic](/quest/0.24/relay-fast-path/quic-engine.md) - owns `kuic` send-buffer storage past `moq-net`'s `Bytes` boundary
