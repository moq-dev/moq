# [M] Eliminate per-packet and per-ACK hot-path allocations and copies in kuic

## Goal

Measured instruction counts and heap allocations per packet/frame drop across `kuic`'s TX, ACK, receive-lease, crypto, and QMux hot paths, keeping only changes that show a measured win on `kuic`'s benches and `just bench-runtime`.

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the `kuic` audit): ✅ plan all verified audit bugs, latency, CPU, and coverage work (rejected: bugs and real-time latency only; drop). This sits in the [performance epic](/quest/m4/perf/README.md). Every change is internal and should be gated by before/after instruction and allocation measurements.

Audit sites to measure and fix:

- **`Schedule` 1-stream fast path & `QUANTUM` (`streams/schedule.rs:31, 70-99, 488-523`)**: With `send_fairness = true`, `Queue::pop()` + `Schedule::sent()` remove and re-insert into `BTreeMap`, triggering a `1 -> 0 -> 1` ~400 B root-node malloc/free on **every packet** when a group has 1 active stream (the common MoQ case). Keep a 1-item inline slot before spilling into `BTreeMap`, and raise `QUANTUM` to at least the path MTU (currently 1200 B < 1452 B Ethernet PMTU, causing extra `pop_next` iterations every packet).
- **`SendBuffer::ack` in-order fast path & `VecDeque` thrashing (`send_buffer.rs:85-106`, `btree_range_set.rs:62-86, 201-205`)**: Fast-path `range.start == base_offset` when `self.acks.is_empty()` to avoid a `BTreeMap` `0 -> 1 -> 0` root alloc/free on every in-order ACKed STREAM frame; move `unacked_segments.shrink_to_fit()` out of the `while` loop with a small minimum capacity floor (e.g., `capacity > 8`) so steady streams don't alloc/free every write/ACK cycle.
- **Spurious `poll_lease` wakeups & copy amplification (`streams/state.rs:335-342`, `streams/lease.rs:134-189`)**: Track contiguous readable bytes in `Assembler` so `StreamsState::received` wakes `Wait::Read` / calls `lease.arrived()` only when `read()` has bytes or `lease.len + contiguous >= want` (or FIN/reset) rather than on every packet; eliminate the per-call temporary `Vec<Bytes>` in `Leased::fill()` (`swole sim` measured 3,072 `grow_one` allocations in `receive_lease_counted[read/streams_16/packets_16]`, [moq-dev/moq#10961](https://github.com/moq-dev/moq/issues/10961)). Eviction (`lease.rs` `unlooked()`) assumes a waiting lease's unread bytes sit behind a gap because every arrival wakes it; with wakes suppressed, partial leases can fill the window and hold eviction off forever. So either `unlooked()` checks the `Assembler`'s contiguous count, or every suppressed waiter wakes when the connection window is spent; an arrival still ranks the stream for eviction (`rank_once()`) even when it suppresses the wake, since a lease that started empty was never ranked by `fill()`; test several incomplete leases sharing one exhausted window, including two initially empty leases each waiting for six bytes in an eight-byte window, and rerun the verify-credit model (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707)).
- **`PartialDecode::finish` per-packet `BytesMut::split_to` promotion (`packet.rs:139, 199-205`, `crypto.rs:161-163`)**: Avoid calling `bytes.split_to(header_len).freeze()`, which promotes every uniquely-owned `BytesMut` to `KIND_ARC` (refcount `malloc` + atomics) and defeats `moq-uring`'s explicit lone-datagram optimization at `rs/moq-uring/src/quic/driver/endpoint.rs:298-318` (#1 allocation site in `swole sim`, 12,802 allocs in `receive_lease_counted`, [moq-dev/moq#10959](https://github.com/moq-dev/moq/issues/10959)). Split header/payload in place like `PacketKey::encrypt` instead of freezing a separate `Bytes`.
- **`Slots::insert` 4->64 realloc-move and chunk churn (`connection/slots.rs:9, 48-70, 96-106`)**: Eliminate the repeated `malloc(4) -> realloc-move(64) -> free(64)` churn every 64 packets on active connections (`swole sim` measured 21.7% cycles and 141.5x alloc churn in `sent_packets::typical_connection`, [moq-dev/moq#10960](https://github.com/moq-dev/moq/issues/10960)), checking `size_of::<Connection>()` (since `Connection` holds 6 `Slots` instances, avoid bloating idle connections unless it pays end-to-end) and keeping sparse-chunk memory bounded.
- **Double-boxed `rustls` crypto trait objects (`crypto/rustls.rs:121-139, 389-409`)**: Remove the double `Box<Box<dyn ...>>` indirection on `PacketKey` and `HeaderKey` so every packet encrypt/decrypt/header-protect/`tag_len` pays one indirection instead of two.
- **ACK & loss hot-path allocations (`connection/mod.rs:1950, 1983-2025, 2091, 2325, 2398`, `frame.rs:476-477`)**: Drain ACK ranges directly from `Slots` chunks instead of inserting descending PNs into `ArrayRangeSet` one by one; reuse scratch `Vec`s on `Connection` for loss, spurious-loss, and `ReceiveTimestamps` encode/decode.
- **Control-frame drain & smaller hot-path wins**: Replace `FxHashSet::iter().next()` + `remove()` (`O(C * N)` bucket rescans in `streams/state.rs:799-803, 883-887`) with `IndexSet::pop()`; avoid dropping `pending` `Retransmits` capacities on every send (`spaces.rs:177`); hash only `&self.bytes[..len]` in `ConnectionId` (`shared.rs:80-86`); iterate set bits of `chunk.mask` in `Slots::values_mut` / `into_values` (`slots.rs:139-150`); stop overcharging `allocation >= 16 KiB` per small QMux STREAM frame (`mux/mod.rs:684`) so QMux stops defragmenting every 3 frames.

Decided 2026-12-07 (maintainer, `/quest-import`): ✅ fold [moq-dev/moq#10959](https://github.com/moq-dev/moq/issues/10959), [moq-dev/moq#10960](https://github.com/moq-dev/moq/issues/10960), and [moq-dev/moq#10961](https://github.com/moq-dev/moq/issues/10961) into this quest so all `kuic` hot-path allocation changes are measured together against `rs/kuic/benches/` and `just bench-runtime` (rejected: separate quests or closing as duplicates).

Measure before and after with instruction counts on `rs/kuic/benches/` and `just bench-runtime`. Drop any sub-item that shows no measurable win.

Public API: none. Wire: none.

## Closes

- [#10959](https://github.com/moq-dev/moq/issues/10959)
- [#10960](https://github.com/moq-dev/moq/issues/10960)
- [#10961](https://github.com/moq-dev/moq/issues/10961)

## Related

- [Relay allocations](/quest/m4/perf/relay-allocs.md) - end-to-end fanout relay heap profile
- [QUIC I/O boundary](/quest/m5/quic-io-boundary.md) - zero-copy RX/TX seam across `moq-uring`
