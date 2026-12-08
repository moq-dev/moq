# [L] Concrete AEAD, slab-pooled streams, and O(1) scheduler in kuic

## Goal

Eliminate `kuic`'s per-packet crypto vtable indirection, stream-map/buffer allocation churn, and 5-`BTreeMap` scheduler overhead so `kuic` state-machine and crypto CPU drops sharply across both `moq-uring` and `moq-tokio`, without changing RFC 9000/10069 wire behavior or breaking non-Linux hosts.

Non-goals: `moq-uring` RX/TX zero-copy driver rewrites (split into [uring-driver-fast-path](/quest/m4/relay-fast-path/uring-driver-fast-path.md)), `moq-tokio` ingress queue bounding (owned by [tokio-ingress-bound](/quest/0.22.x-later/tokio-ingress-bound.md)), or `AF_XDP` ([AF_XDP QUIC](/quest/m5/quic-af-xdp.md)).

## Plan

Baseline (2026-11-28 audit): QUIC + TLS + sockets cost ~49.8k to 51.0k instructions/frame in `chat`/`fanout` (23 to 27% of the current relay, and ~80%+ once [SPMC fanout](/quest/m4/relay-fast-path/spmc-fanout.md) and [Unboxed egress](/quest/m4/relay-fast-path/unboxed-egress.md) land).

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split the old `[XL]` `quic-engine.md` into `kuic` internals (this quest, Workstreams 1-2, requiring multipath) and `moq-uring` driver optimizations ([uring-driver-fast-path](/quest/m4/relay-fast-path/uring-driver-fast-path.md), Workstream 3), keeping the standalone `moq-tokio` ingress queue bound in [tokio-ingress-bound](/quest/0.22.x-later/tokio-ingress-bound.md).

Workstreams (measure each with `rs/kuic/benches/`, `just bench-runtime`, and `just bench-profile instructions`; drop any sub-change without a measurable win):
1. **Concrete 1-RTT cipher enum (`rs/kuic/src/crypto/rustls.rs:182-191`, `crypto.rs:97-102`):** Replace double-boxed `Box<Box<dyn rustls::quic::PacketKey>>` and `HeaderKey` with a concrete enum (`Aes128Gcm`, `Aes256Gcm`, `ChaCha20Poly1305`) invoking `rind` in-place with zero vtable indirection per packet. Because `rustls::quic::Connection` / `Secrets` yields opaque `Box<dyn PacketKey>`, add an explicit downcast/concrete-type extraction hook in `rind-rustls` (falling back to `dyn PacketKey` for non-`rind` providers) while preserving negotiated provider selection and key updates. After [QUIC multipath core](/quest/m3/quic-multipath/core.md) ([moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)), carry path ID into nonce derivation on seal and open, keep RFC 10069 vectors, test equal packet numbers on distinct paths before and after key updates, and keep path 0 byte-compatible with RFC 9001.
2. **Slab-pooled QUIC streams and O(1) scheduler (`rs/kuic/src/connection/streams/{state.rs:33,schedule.rs:71-195}`, `waits.rs:71`, `packet_builder.rs:89`):** Replace `FxHashMap<StreamId, Option<Box<Send>>>`, per-stream `VecDeque`/`RangeSet` churn, `Waits::streams` `FxHashMap` `shrink_to_fit()` thrashing, and the 5-`BTreeMap` `Schedule` with a pooled `Slab<Send>`, an inline 1-packet stream fast path (no heap allocs for single-packet groups), and an O(1) priority-bucket queue. Strip per-packet `trace_span!("send")` (`packet_builder.rs:89`) and unnecessary RNG calls.

Coordinate with [Eliminate per-packet and per-ACK hot-path allocations in kuic](/quest/m4/perf/quic-hot-path-allocs.md): absorb its overlapping `Schedule`, `SendBuffer`, and double-boxed `rustls` crypto items (or land them first if that quest starts earlier) so neither quest duplicates work.

Acceptance:
- Before/after `just bench-profile instructions` (`chat`, `fanout`, `video` on `io-uring-workers` and `tokio-workers`), `just bench-runtime`, `just rs quic-sim`, and `just test interop --all`.
- Repeat [the kuic performance rule](/rs/kuic/AGENTS.md)'s measurement on both routes (multipath disabled, and negotiated with one path against its budget).

Public API: none (`kuic` is in-tree; internal trait/buffer boundaries may break). Wire: none.

## Required

- [QUIC multipath core](/quest/m3/quic-multipath/core.md) - the many-path route, per-path packet protection, and transmit metadata in [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)

## Related

- [Eliminate per-packet and per-ACK hot-path allocations and copies in kuic](/quest/m4/perf/quic-hot-path-allocs.md) - narrower allocation fixes overlapping Workstreams 1-2 (`Schedule`, `SendBuffer`, double-boxed `rustls` keys)
- [moq-uring zero-copy RX and worker-fused TX](/quest/m4/relay-fast-path/uring-driver-fast-path.md) - driver-layer fast path building on these `kuic` wins
- [Bound moq-tokio QUIC ingress queue](/quest/0.22.x-later/tokio-ingress-bound.md) - standalone `moq-tokio` DoS bound
- [Opt-in Linux AF_XDP QUIC UMEM backend and multi-buffer VAES](/quest/m5/quic-af-xdp.md) - kernel-bypass follow-on once userspace reaches this ceiling
