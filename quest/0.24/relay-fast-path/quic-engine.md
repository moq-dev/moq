# [XL] Slab-pooled zero-copy kuic, concrete AEAD, and worker-fused TX

## Goal

Collapse `kuic` and `moq-uring` transport, crypto, and driver CPU from ~50k instructions/frame down to ~3k to 6k instructions/frame on `chat`/`fanout` and lift single-core bulk GSO video throughput to 15 to 40+ Gbps/core, without changing RFC 9000 wire behavior or breaking `moq-tokio` on non-Linux hosts.

Non-goals: kernel bypass via `AF_XDP` (owned by AF_XDP QUIC); changing QUIC wire protocol or public `moq-tokio` API.

## Plan

Baseline (2026-11-28 audit): QUIC + TLS + sockets cost ~49.8k to 51.0k instructions/frame in `chat`/`fanout` (23 to 27% of the current relay, and ~80%+ once SPMC fanout and [Unboxed egress](/quest/0.24/relay-fast-path/unboxed-egress.md) land).

Workstreams (measure each performance sub-change with `rs/kuic/benches/`, `just bench-runtime`, and `just bench-profile instructions`; drop any pure performance sub-change that shows no measurable win, never dropping the item 4 ingress safety bound below):

1. **Concrete 1-RTT cipher enum**: Replace double-boxed `Box<Box<dyn rustls::quic::PacketKey>>` and `HeaderKey` in `rs/kuic/src/crypto/rustls.rs` with a concrete enum (`Aes128Gcm`, `Aes256Gcm`, `ChaCha20Poly1305`) invoking `rind` in-place with zero vtable indirection per packet. Preserve the negotiated provider and key-update behavior. [QUIC multipath core](/quest/0.23/quic-multipath/README.md) ([moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)) lands first: carry the path ID into nonce derivation on both seal and open, keep the RFC 10069 vectors, test equal packet numbers on distinct paths before and after a key update, and keep path 0 byte-compatible with RFC 9001.
2. **Slab-pooled QUIC streams and O(1) scheduler**: Replace `FxHashMap<StreamId, Option<Box<Send>>>`, per-stream `VecDeque`/`RangeSet` churn, `Waits::streams` `FxHashMap` `shrink_to_fit()` thrashing, and the 5-`BTreeMap` `Schedule` (`rs/kuic/src/connection/streams/schedule.rs:71-195`) with a pooled `Slab<Send>`, an inline 1-packet stream fast path (no `VecDeque`/`RangeSet` heap allocs for single-packet groups), and an O(1) priority-bucket queue. Also strip per-packet `trace_span!` (`packet_builder.rs:88`) and RNG calls where unnecessary.
3. **Zero-copy RX and driver fast path (`moq-uring`)**:
   - Accept borrowed `&mut [u8]` slices from the `io_uring` provided-buffer ring into `Endpoint::handle` for in-place 1-RTT decryption (eliminating `BytesMut::from(packet.payload())` at `rs/moq-uring/src/quic/driver/endpoint.rs:300`), while keeping receive-budget accounting bounded so a retained slice cannot pin an entire GRO batch.
   - Stop snapshotting `conn.stats()` + BBR3 metrics on every RX/TX (`connection.rs:898`, `endpoint.rs:351`); compute/export stats lazily or per tick.
   - Cache `SendHdr`/`sockaddr_storage`/CMSG templates per transmit path instead of zeroing and rebuilding them per `sendmsg` (`rs/moq-uring/src/udp.rs:1245-1354`). Keep the transmit's local handle, destination, and interface metadata together and refresh the template when they change. Drive `poll_transmit` directly from the worker's fanout batch instead of bouncing through 2,000 separate `kio::Tasks` `Driver` wakeups.
   - Extend [the runtime-free QUIC driver](/quest/0.23.x/quic-sansio-driver.md)'s `poll_transmit` with the caller-owned TX buffer / lease contract (writing into caller-owned TX pool buffers with stable ownership) that Registered TX buffers and SENDMSG_ZC build on.
4. **`moq-tokio` ingress queue bound and driver contention** (absorbed 2026-12-07 from deleted `quic-lock-contention` and `quic-io-boundary`):
   - **Safety bound (exempt from the measurable-win drop rule)**. Preserve the [per-connection datagram bound](https://github.com/moq-dev/moq/pull/11540#issuecomment-7714370910) in `rs/moq-tokio/src/quic/driver/events.rs`. Excess datagrams drop locally and control events always get through. Evaluate batch dispatch or backpressure against that baseline without letting one stalled peer block the shared socket.
   - Profile `moq-tokio`'s connection mutex under GRO/batching and evaluate whether quinn's batched `read_datagrams` (`2697de1e`) pays off once `kuic` stream scheduling and cipher overhead drop.

Decided 2026-12-28 (maintainer, `/quest-plan` bench gaps to `0.23.x`): ✅ split `#10959` (`PartialDecode::finish`) and `#10960` (`Slots::insert`) out into [kuic-packet-path-allocs](/quest/0.23.x/kuic-packet-path-allocs.md) (and dropped already-closed `#10961`, fixed in `#11434`), keeping this `[XL]` transport rewrite in `0.24`.

Acceptance:

- Before/after `just bench-profile instructions` (`chat`, `fanout`, `video` on `io-uring-workers` and `tokio-workers`), `just bench-runtime`, `just rs quic-sim`, and `just test interop --all`.
- Repeat [the kuic performance rule](/rs/kuic/AGENTS.md)'s instruction count (`just bench-kuic count`) on both routes (multipath disabled, and negotiated with one path) and validate transmit metadata on a connection with two paths as it changes paths.
- Target: transport layer drops from ~50k to ~3k to 6k instructions/frame, and `moq-tokio` inherits all `kuic` state-machine and crypto wins.

Public API: none (`kuic` is in-tree; internal trait/buffer boundaries may break). Wire: none.

## Required

- [kuic opens multipath to its users](/quest/0.23/quic-multipath/path-api.md) - the last of the multipath protocol's pieces, which rebuild [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897): the many-path route, and the transmit metadata (`Transmit::local`) the last one makes public; the loops this rewrites are `Conn<R>`'s, compiled once per route, and rewriting them first would port the pieces' per-path changes twice

## Related

- [Eliminate kuic packet-path allocations in PartialDecode::finish and Slots::insert](/quest/0.23.x/kuic-packet-path-allocs.md) - split out of item 5 into `0.23.x`
