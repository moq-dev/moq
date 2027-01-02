# [M] Shard moq-webrtc UDP demux with ufrag-routed workers and batched I/O

## Goal

Eliminate single-task UDP lock serialization and per-datagram heap copies in `rs/moq-webrtc/src/server/mux.rs` by replacing its single `demux`/`follow` task, global `Arc<Mutex<Registry>>`, and per-packet `data.to_vec()` with ufrag-routed sharded UDP workers (cross-worker handoff for unknown-address STUN/ICE switches, per-worker 4-tuple fast-path cache for established SRTP/RTP, and batched `recvmmsg`/`sendmmsg` over pooled `Bytes`), keeping multi-candidate ICE joins and NAT rebinds working cleanly.

Non-goals: hoisting MoQ/codec framing across WHEP viewers (split into parallel [webrtc-shared-framing-hub.md](/quest/0.24/webrtc-shared-framing-hub.md)), replacing `str0m` or sharing RTP packetization / NACK history ([webrtc-adopt-kodecs.md](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md)), or changing WHIP ingest semantics or WebRTC public HTTP/SDP APIs.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ split unblocked `moq-webrtc` server/fanout fixes from the shared NACK ring upgrade so they land without waiting on upstream.

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `[L]` `webrtc-sharded-udp-and-shared-framing.md`: UDP demux sharding (`server/mux.rs`, `ice/agent.rs`) and per-rendition egress framing sharing (`egress.rs`) touch disjoint modules and have zero dependency on each other, so splitting lets both run in parallel while [webrtc-adopt-kodecs.md](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md) replaces `str0m` with `kodecs-webrtc` and [webrtc-graduate-rattle.md](/quest/0.24/rattle-gateways/webrtc-graduate-rattle.md) graduates `rattle/moq_webrtc`.

### Traced baseline

- `rs/moq-webrtc/src/server/mux.rs:726-795`: All inbound UDP packets across every WebRTC session funnel through one `demux`/`follow` task locking one global `Arc<Mutex<Registry>>` and heap-allocating `data.to_vec()` per datagram (`mux.rs:733, 738`).
- `rs/moq-webrtc/src/server/mux.rs` (`Registry::by_ufrag`, `Session.addrs`): New WHIP/WHEP sessions are registered by ICE ufrag before any peer address is known, and a live session may hold multiple candidate 4-tuples or rebind NAT addresses, so naive `SO_REUSEPORT` 4-tuple hashing to isolated worker-local tables cannot locate new or migrated peers.

### Approach

1. Encode the owning worker index in each server-generated ICE ufrag (mirroring QUIC CID routing in `kuic-sock`), so any worker receiving a STUN binding request for an unknown 4-tuple parses the ufrag and forwards it straight to the owning worker without a global mutex.
2. Maintain a lock-free or per-worker 4-tuple fast-path table (updated when ICE learns or migrates a peer's `Session.addrs`, with cross-worker forwarding if kernel `SO_REUSEPORT` hashes a migrated 4-tuple onto a different worker) so steady-state SRTP/RTP packets route with zero global lock contention.
3. Read inbound bursts via `recvmmsg` into pooled slab `Bytes` buffers (eliminating per-datagram `data.to_vec()`) and flush outbound bursts via `sendmmsg` (falling back cleanly on platforms/simulators without `SO_REUSEPORT` or `recvmmsg`).
4. **Physics floor & verification**: Compute and measure against the SRTP/UDP hardware floor (~2k–4k instr/SRTP-packet for AES-GCM + UDP syscall amortized over batches, targeting linear core scaling and multi-Gbps/core per worker; if `recvmmsg`/`sendmmsg` syscalls remain dominant after sharding, file a follow-up for `io_uring` UDP). Sweep WHEP/WHIP fanout over broadcasts x viewers (reusing `rs/moq-webrtc/benches/webrtc_gateway.rs` and [moq-dev/moq#12753](https://github.com/moq-dev/moq/issues/12753)) including multi-candidate ICE joins and NAT rebind tests, reporting instr/packet, Gbps/core, CPU, and RAM per delivered frame across clean and bufferbloated paths, plus `just check`.

Public API: none. Wire: none.

## Related

- [Share MoQ subscription and codec framing across WHEP viewers in moq-webrtc](/quest/0.24/webrtc-shared-framing-hub.md) - parallel `egress.rs` WHEP framing hub quest
- [Replace str0m with kodecs-webrtc and shared RTP NACK ring in moq-webrtc](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md) - downstream `kodecs-webrtc` + shared NACK ring work
- [Graduate rattle/moq_webrtc (mux, ice, rate, sdp) from kixel-ai/snek](/quest/0.24/rattle-gateways/webrtc-graduate-rattle.md) - downstream Rattle `webrtc_mux` graduation
- [#12753](https://github.com/moq-dev/moq/issues/12753) - adds WebRTC fan-out benchmark sweeps
