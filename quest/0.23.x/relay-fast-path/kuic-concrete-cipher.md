# [M] Replace boxed 1-RTT packet and header keys with concrete rind cipher enum in kuic

## Goal

Replace double-boxed `Box<Box<dyn rustls::quic::PacketKey>>` and `HeaderKey` in `rs/kuic/src/crypto/rustls.rs` with a concrete cipher enum (`Aes128Gcm`, `Aes256Gcm`, `ChaCha20Poly1305`) invoking `rind` in-place with zero vtable indirection per packet, cutting QUIC crypto CPU overhead while preserving RFC 9001, RFC 10069 per-path packet protection, and negotiated provider / key-update semantics.

Non-goals: slab-pooling QUIC streams ([kuic-slab-streams.md](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md)), `moq-uring` RX/TX driver rewrites ([uring-zero-copy-tx.md](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md)), or changing QUIC wire behavior or public `moq-tokio` API.

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `[XL]` `quic-engine.md` so each independent transport optimization lands, profiles, and passes `just bench-kuic count` in parallel.

Steps:
- Replace `Box<Box<dyn rustls::quic::PacketKey>>` and `HeaderKey` on the 1-RTT packet protection hot path in `rs/kuic/src/crypto/rustls.rs` with a concrete enum (`Aes128Gcm`, `Aes256Gcm`, `ChaCha20Poly1305`) invoking `rind` directly in place with zero vtable indirection (keeping a boxed fallback only if a caller supplies an unrecognized custom provider).
- Preserve the negotiated provider, key-update behavior, and [per-path packet protection](https://github.com/moq-dev/moq/pull/10551). Carry the path ID into nonce derivation on both seal and open, keep the RFC 10069 vectors, test equal packet numbers on distinct paths before and after a key update, and keep path 0 byte-compatible with RFC 9001.
- Measure before/after with `rs/kuic/benches/`, `just bench-kuic count` (on both routes: multipath disabled, and negotiated with one path), `just bench-runtime`, `just bench-profile instructions` (`chat`, `fanout`, `video`), `just rs quic-sim`, and `just test interop --all`. Drop if profiling shows no measurable win.

Public API: none (`kuic` is in-tree). Wire: none.

## Related

- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - parent performance epic
- [Slab-pooled QUIC streams and O(1) scheduler in kuic](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md) - parallel `kuic` stream/scheduler optimization
- [Zero-copy RX and worker-fused TX in moq-uring](/quest/0.23.x/relay-fast-path/uring-zero-copy-tx.md) - parallel `io_uring` driver optimization
- [Eliminate kuic packet-path allocations in PartialDecode::finish and Slots::insert](/quest/0.23.x/kuic-packet-path-allocs.md) - earlier isolated `kuic` packet-path allocation cleanup
