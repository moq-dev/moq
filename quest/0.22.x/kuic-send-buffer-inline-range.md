# [S] Short-circuit in-order SendBuffer::ack and make kuic's RangeSet inline-first

## Goal

Eliminate `BTreeMap` heap allocations on in-order and lightly-reordered QUIC send streams in `kuic` by:

- Short-circuiting contiguous prefix acknowledgments in `SendBuffer::ack` before touching `self.acks`.
- Replacing `kuic`'s `RangeSet(BTreeMap<u64, u64>)` with an inline-first representation that stores small range sets inline (zero heap allocation) and promotes to `BTreeMap` only past its inline threshold, demoting back when small.

Non-goals: changing wire behavior, public `kuic` API, `ArrayRangeSet` (already inline via `TinyVec`), or stream slab pooling and 1-packet stream fast paths (owned by [quic-engine](/quest/m4/relay-fast-path/quic-engine.md)).

## Plan

Decided 2026-12-13 (maintainer, `/quest-plan` from MsQuic and `quicst` research): ✅ adopt `SendBuffer::ack` in-order fast path and inline-first `RangeSet` as a standalone patch-safe quest in `0.22.x` so it lands without waiting on multipath or `quic-engine.md` (rejected: deferring into `quic-engine.md`; dropping).

Current waste verified in tree:
- `SendBuffer::ack` (`rs/kuic/src/connection/send_buffer.rs:75-112`) unconditionally inserts into `self.acks` (`RangeSet(BTreeMap<u64, u64>)`) and immediately calls `self.acks.pop_min()` when `range.start == base_offset`. Every active stream allocates a `BTreeMap` leaf node on its very first in-order ACK and holds it until drop, even with zero reordering.
- `RangeSet` (`rs/kuic/src/range_set/btree_range_set.rs`) is used in only four places (`SendBuffer.acks`, `SendBuffer.retransmits`, `Observations.ranges`, `StreamsState.skipped`) — all almost always empty or holding 1–4 ranges, yet each allocates a `BTreeMap` node on first insert.

Implementation guidance:
1. **In-order prefix fast path (`rs/kuic/src/connection/send_buffer.rs`)**: In `SendBuffer::ack`, when `range.start == base_offset` and `self.acks.is_empty()` (or after advancing `base_offset` directly by `range.end - range.start` and then draining any now-contiguous `self.acks` prefix), advance `unacked_segments` directly without inserting `range` into `self.acks`. Also skip `self.retransmits.remove(...)` when `self.retransmits.is_empty()`.
2. **Inline-first `RangeSet` (`rs/kuic/src/range_set/`)**: Back `RangeSet` with an enum whose small variant holds up to 4 sorted disjoint `Range<u64>` inline (check `size_of::<Send>()` and `rs/kuic/tests/layout.rs` so inline capacity does not regress idle stream/connection size), promoting to `BTreeMap<u64, u64>` past capacity (preserving worst-case `O(log n)` under adversarial gap attacks) and demoting back when empty or `<= 2` ranges.
3. **Verification**:
   - Existing `common_set_tests!` differential tests against `RefRangeSet` in `rs/kuic/src/range_set/tests.rs` plus proptest covering promotion/demotion boundaries.
   - Regression test proving an in-order write+ack stream lifecycle performs zero `RangeSet` heap allocations (and fails on the old `SendBuffer::ack`).
   - Before/after `just bench-kuic count` (confirming instruction reduction on stream write/ack benches and no regression above 1% on unnegotiated paths) and `cargo test -p kuic`.

Public API: none. Wire: none.

## Related

- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/m4/relay-fast-path/quic-engine.md) - broader stream slab pooling and 1-packet stream fast path
