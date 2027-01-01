# [M] Slab-pooled QUIC streams and O(1) scheduler in kuic

## Goal

Replace `FxHashMap<StreamId, Option<Box<Send>>>`, per-stream `VecDeque`/`RangeSet` churn, `Waits::streams` `FxHashMap` `shrink_to_fit()` thrashing, and the 5-`BTreeMap` `Schedule` (`rs/kuic/src/connection/streams/schedule.rs:71-195`) in `rs/kuic` with a pooled `Slab<Send>`, an inline 1-packet stream fast path (zero `VecDeque`/`RangeSet` heap allocations for single-packet MoQ groups), and an O(1) priority-bucket queue, cutting stream-heavy relay CPU and per-stream heap overhead without changing RFC 9000 wire behavior.

Non-goals: concrete 1-RTT cipher enum ([kuic-concrete-cipher.md](/quest/0.23.x/relay-fast-path/kuic-concrete-cipher.md)), `moq-uring` driver rewrites ([uring-zero-copy-tx.md](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md)), or changing QUIC wire behavior.

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `[XL]` `quic-engine.md` so each independent transport optimization lands, profiles, and passes `just bench-kuic count` in parallel.

Steps:
- Replace `FxHashMap<StreamId, Option<Box<Send>>>`, per-stream `VecDeque`/`RangeSet` churn, `Waits::streams` `FxHashMap` `shrink_to_fit()` thrashing, and the 5-`BTreeMap` `Schedule` (`rs/kuic/src/connection/streams/schedule.rs:71-195`) with a pooled `Slab<Send>`, an inline 1-packet stream fast path, and an O(1) priority-bucket queue.
- Strip per-packet `trace_span!` (`packet_builder.rs:88`) and RNG calls where unnecessary.
- Measure before/after with `rs/kuic/benches/`, `just bench-kuic count` (on both routes: multipath disabled, and negotiated with one path), `just bench-runtime`, `just bench-profile instructions` (`chat`, `fanout`, `video`), `just rs quic-sim`, and `just test interop --all`. Drop any pure performance sub-change that shows no measurable win.

Public API: none (`kuic` is in-tree). Wire: none.

## Related

- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - parent performance epic
- [Replace boxed 1-RTT packet and header keys with concrete rind cipher enum in kuic](/quest/0.23.x/relay-fast-path/kuic-concrete-cipher.md) - parallel `kuic` crypto optimization
- [Measure and cut relay per-connection idle RAM](/quest/0.23.x/relay-idle-connection-ram.md) - complementary idle RAM reductions
- [Schedule datagrams by urgency in kuic](/quest/0.24/kuic-datagram-schedule.md) - interacts with the `kuic` stream/datagram scheduler
- [Eliminate kuic packet-path allocations in PartialDecode::finish and Slots::insert](/quest/0.23.x/kuic-packet-path-allocs.md) - earlier isolated `kuic` packet-path allocation cleanup
