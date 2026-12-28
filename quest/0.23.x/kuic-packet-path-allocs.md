# [M] Eliminate kuic packet-path allocations in PartialDecode::finish and Slots::insert

## Goal

Remove the two remaining top `swole sim` packet-path heap allocation hotspots in `rs/kuic`:

1. `PartialDecode::finish` promoting every uniquely-owned incoming `BytesMut` to a refcounted `Bytes` via `bytes.split_to(header_len).freeze()` ([moq-dev/moq#10959](https://github.com/moq-dev/moq/issues/10959)).
2. `Slots::insert` causing `malloc(4) -> realloc(64) -> free` churn every 64 packets ([moq-dev/moq#10960](https://github.com/moq-dev/moq/issues/10960)).

Verified with before/after `swole sim` allocation/cycle profiles, `just bench-kuic count`, and `just bench-profile instructions`.

Non-goals: the broader concrete-AEAD enum, slab-pooled stream scheduler, and `io_uring` zero-copy RX rewrite owned by [quic-engine](/quest/0.24/relay-fast-path/quic-engine.md); changing QUIC wire behavior or public `kuic` APIs; bloating idle connections' six `Slots` or unbounding sparse-chunk memory. ([moq-dev/moq#10961](https://github.com/moq-dev/moq/issues/10961) in `Leased::fill` already landed in `#11434`.)

## Plan

Decided 2026-12-28 (maintainer, `/quest-plan` bench gaps to `0.23.x`): ✅ split `#10959` and `#10960` out of `[XL]` [quic-engine](/quest/0.24/relay-fast-path/quic-engine.md) into a standalone `[M]` quest in `0.23.x` so these isolated packet-path allocation wins land without waiting on the full `0.24` transport rewrite (rejected: moving the entire `[XL]` `quic-engine.md` into `0.23.x`; leaving `#10959`/`#10960` in `0.24`).

### Workstreams

Measure each sub-change independently; drop a sub-change only if measurement shows no win:

1. **`PartialDecode::finish` (`rs/kuic/src/packet.rs:131,147,211`, `rs/kuic/src/crypto.rs`)** ([#10959](https://github.com/moq-dev/moq/issues/10959)):
   - Stop `bytes.split_to(header_len).freeze()` from promoting every uniquely-owned `BytesMut` into a heap-refcounted `Bytes` (`12,802` allocations in `receive_lease_counted[read/streams_16/packets_16]`, 1 per incoming packet, defeating `moq-uring`'s lone-datagram path).
   - Split header and payload in place like `PacketKey::encrypt` without allocating a shared header buffer, keeping `Packet` ownership and AEAD/header-protection decryption sound for both single-packet and coalesced datagrams.
2. **`Slots::insert` (`rs/kuic/src/connection/slots.rs:70`)** ([#10960](https://github.com/moq-dev/moq/issues/10960)):
   - Remove the `malloc(4) -> realloc(64) -> free` churn every 64 packets (`21.7%` of estimated cycles and `141.5x` alloc churn in `sent_packets::typical_connection`), while keeping idle connections' six `Slots` compact and sparse-chunk memory bounded.
3. **Verification**:
   - Run `just bench-kuic count` (per [rs/kuic/AGENTS.md](/rs/kuic/AGENTS.md)), `swole sim` on `rs/kuic/benches/{receive,streams,wire,sent_packets}.rs`, `just rs quic-sim`, `just bench-profile instructions`, and `just check`.

Public API: none (`kuic` internals only). Wire: none.

## Closes

- [#10959](https://github.com/moq-dev/moq/issues/10959)
- [#10960](https://github.com/moq-dev/moq/issues/10960)

## Related

- [Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX](/quest/0.24/relay-fast-path/quic-engine.md) - broader `0.24` QUIC/crypto/`io_uring` transport rewrite
