# [M] Zero-copy RX and worker-fused TX in moq-uring

## Goal

Eliminate per-packet RX buffer copies, per-RX/TX stats snapshots, per-`sendmsg` `SendHdr`/CMSG zeroing, and per-connection `Driver` wakeup hops in `rs/moq-uring`, and extend `kuic`'s `poll_transmit` with a caller-owned TX buffer / lease contract so `io_uring` workers drive QUIC RX/TX directly from provided-buffer and TX-pool rings without breaking `moq-tokio` on non-Linux hosts. Measure single-core bulk GSO video throughput before and after against the [original transport target](https://github.com/moq-dev/moq/blob/62271cd3a310e88d032630478bde33676d0a8c34/quest/0.24/relay-fast-path/quic-engine.md#L5) of 15 to 40+ Gbps per core.

Non-goals: kernel bypass via `AF_XDP`; concrete 1-RTT cipher enum ([kuic-concrete-cipher.md](/quest/0.23.x/relay-fast-path/kuic-concrete-cipher.md)); slab-pooled `kuic` streams ([kuic-slab-streams.md](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md)); or changing QUIC wire behavior or public `moq-tokio` API.

## Plan

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `[XL]` `quic-engine.md` so `moq-uring`'s RX/TX fast path lands and measures independently of `kuic`'s crypto/stream rewrites and `moq-tokio`'s ingress work.

Steps:
- Accept borrowed `&mut [u8]` slices from the `io_uring` provided-buffer ring into `Endpoint::handle` for in-place 1-RTT decryption (eliminating `BytesMut::from(packet.payload())` at `rs/moq-uring/src/quic/driver/endpoint.rs:300`), while keeping receive-budget accounting bounded so a retained slice cannot pin an entire GRO batch.
- Stop snapshotting `conn.stats()` + BBR3 metrics on every RX/TX (`connection.rs:898`, `endpoint.rs:351`); compute/export stats lazily or per tick.
- Cache `SendHdr`/`sockaddr_storage`/CMSG templates per transmit path instead of zeroing and rebuilding them per `sendmsg` (`rs/moq-uring/src/udp.rs:1245-1354`). Keep the transmit's local handle, destination, and interface metadata together and refresh the template when they change (validate transmit metadata on a connection with two paths as it changes paths). Drive `poll_transmit` directly from the worker's fanout batch instead of bouncing through 2,000 separate `kio::Tasks` `Driver` wakeups.
- Extend [the runtime-free QUIC driver](/quest/0.23.x/quic-sansio-driver.md)'s `poll_transmit` with the caller-owned TX buffer / lease contract (writing into caller-owned TX pool buffers with stable ownership) for future Registered TX buffers and `SENDMSG_ZC`.
- Add a bulk video workload with GSO enabled and no application rate cap. Pin the relay to one core, run the load generator separately and raise offered load until delivered throughput plateaus. Verify GSO batching and rule out a sender or receiver bottleneck before reporting saturation.
- Measure before/after with `just bench-profile instructions` (`chat`, `fanout`, `video` on `io-uring-workers`), `just bench-runtime`, `just bench-kuic count`, `just rs quic-sim`, and `just test interop --all`. Drop any pure performance sub-change that shows no measurable win.

Public API: none (internal `kuic` / `moq-uring` driver boundary). Wire: none.

## Hosts

- linux - `io_uring` driver and benchmarks are Linux-only

## Related

- [Relay data-plane 10x to 100x fast path](/quest/0.23.x/relay-fast-path/README.md) - parent performance epic
- [Spike: unified sans-IO QUIC, HTTP/3 WebTransport, and QMux engine in kuic](/quest/0.23.x/quic-sansio-driver.md) - pairs with caller-owned TX buffers on the unified driver
- [Batch cross-connection UDP sends via sendmmsg in kuic-sock and moq-tokio](/quest/0.23.x/tokio-sendmmsg-batch.md) - sibling batched TX work for `moq-tokio`
- [Replace boxed 1-RTT packet and header keys with concrete rind cipher enum in kuic](/quest/0.23.x/relay-fast-path/kuic-concrete-cipher.md) - parallel `kuic` crypto optimization
- [Slab-pooled QUIC streams and O(1) scheduler in kuic](/quest/0.23.x/relay-fast-path/kuic-slab-streams.md) - parallel `kuic` stream/scheduler optimization
