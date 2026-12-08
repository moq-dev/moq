# [L] Zero-copy RX, cached SendHdr templates, and worker-fused TX in moq-uring

## Goal

Collapse `moq-uring`'s per-packet RX/TX copy, stats-snapshot, `SendHdr` zeroing, and task-wakeup overhead to bring combined `kuic` + `moq-uring` transport CPU down to ~3k to 6k instructions/frame on `chat`/`fanout` and lift single-core bulk GSO video throughput to 15 to 40+ Gbps/core, coordinating its transmit buffer boundary with [QUIC I/O boundary](/quest/m5/quic-io-boundary.md).

## Plan

Decided 2026-12-07 (maintainer, `/quest-plan`): ✅ split Workstream 3 (`moq-uring` driver fast path) out of `quest/m4/relay-fast-path/quic-engine.md` so `kuic` internals and `moq-uring` I/O optimizations land and measure cleanly in separate PRs, refreshing stale line citations (`endpoint.rs:312,363`, `connection.rs:892`).

Workstreams (measure each with `just bench-runtime` and `just bench-profile instructions`; drop any sub-change without a measurable win):
- **Zero-copy RX (`rs/moq-uring/src/quic/driver/endpoint.rs:312`):** Accept borrowed `&mut [u8]` slices from the `io_uring` provided-buffer ring into `Endpoint::handle` for in-place 1-RTT decryption (eliminating `BytesMut::from(packet.payload())`), keeping receive-budget accounting bounded so a retained slice cannot pin an entire GRO batch.
- **Lazy stats (`rs/moq-uring/src/quic/driver/connection.rs:892`, `endpoint.rs:363`):** Stop snapshotting `conn.stats()` and BBR3 metrics on every RX/TX; compute/export lazily or per tick.
- **Cached `SendHdr` & worker-fused TX (`rs/moq-uring/src/udp.rs:1245-1354`):** Cache `SendHdr`/`sockaddr_storage`/CMSG templates per transmit path (keeping local handle, destination, and interface metadata together and refreshing on multipath route switches) instead of zeroing per `sendmsg`. Drive `poll_transmit` directly from the worker's fanout batch instead of bouncing through 2,000 separate `kio::Tasks` `Driver` wakeups.
- **Transmit buffer contract coordination:** Coordinate `poll_transmit`'s caller-owned TX buffer contract with [QUIC I/O boundary](/quest/m5/quic-io-boundary.md) (which owns that contract for [Registered TX buffers](/quest/m5/3204-moq-uring-register-tx-pool-buffers-for-zero-copy-sends.md), [SENDMSG_ZC](/quest/m5/3201-moq-uring-use-sendmsg-zc-for-large-udp-gso-trains.md), and [the runtime-free QUIC driver](/quest/m4/quic-sansio-driver.md)) rather than inventing a competing transmit interface here.

Acceptance:
- Before/after `just bench-profile instructions` (`chat`, `fanout`, `video` on `io-uring-workers`), `just bench-runtime`, and `just test interop --all`, validating cached transmit metadata across multipath path switches.

Public API: none. Wire: none.

## Hosts

- linux - `moq-uring` targets Linux `io_uring`

## Required

- [Concrete AEAD, slab-pooled streams, and O(1) scheduler in kuic](/quest/m4/relay-fast-path/quic-engine.md) - lands the `kuic` crypto and stream-scheduler fast path first

## Related

- [Redesign the QUIC I/O boundary around io_uring](/quest/m5/quic-io-boundary.md) - single owner of the caller-owned `poll_transmit` buffer contract shared by `#3204`, `#3201`, and `quic-sansio-driver`
- [Registered TX buffers](/quest/m5/3204-moq-uring-register-tx-pool-buffers-for-zero-copy-sends.md) - registers TX pool buffers atop `quic-io-boundary.md`
- [SENDMSG_ZC](/quest/m5/3201-moq-uring-use-sendmsg-zc-for-large-udp-gso-trains.md) - zero-copy sends atop `quic-io-boundary.md`
- [A runtime-free QUIC driver](/quest/m4/quic-sansio-driver.md) - shares the `quic-io-boundary.md` transmit contract
