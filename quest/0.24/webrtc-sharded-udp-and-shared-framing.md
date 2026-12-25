# [L] Shard moq-webrtc UDP demux and share MoQ/codec framing across WHEP viewers

## Goal

Eliminate *N*x MoQ/mux task multiplication and single-task UDP lock serialization in `rs/moq-webrtc` by: (1) replacing `rs/moq-webrtc/src/server/mux.rs`'s single `demux`/`follow` task, global `Mutex<Registry>`, and per-packet `data.to_vec()` with ufrag-routed sharded UDP workers (cross-worker handoff for unknown-address STUN/ICE switches, per-worker 4-tuple fast-path cache for established SRTP/RTP, and batched `recvmmsg`/`sendmmsg` over pooled `Bytes`), and (2) hoisting broadcast catalog following, MoQ track subscription, and `moq-mux` container/codec bitstream framing to one shared per-rendition fanout hub feeding all *N* WHEP viewers on that broadcast.

Non-goals: replacing `str0m` or sharing RTP packetization / NACK history across viewers (owned by [Switch moq-webrtc to kodecs-webrtc with shared RTP packetization and NACK ring](/quest/0.24/webrtc-kodecs-shared-rtp-nack.md)); changing WHIP ingest semantics or WebRTC public HTTP/SDP APIs.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ split unblocked `moq-webrtc` server/fanout fixes (sharded UDP demux + shared MoQ/catalog/codec framing) from the `kodecs-webrtc` migration so they can land in parallel without blocking on `moq-dev/kodecs`.

### Traced baseline

- `rs/moq-webrtc/src/egress.rs:148-228`: Every WHEP viewer constructs its own `EgressSource`, spawning 4 tasks (`follow_catalog` + 2 `Pump`s + `Session`) and 2 `mpsc::channel(64)` queues, independently subscribing to MoQ and decoding `moq-mux` containers and H.264/VP8/AV1 framing per viewer.
- `rs/moq-webrtc/src/server/mux.rs:726-795`: All inbound UDP packets across every WebRTC session funnel through one `demux`/`follow` task locking one global `Arc<Mutex<Registry>>` and heap-allocating `data.to_vec()` per datagram (`mux.rs:733, 738`).
- `rs/moq-webrtc/src/server/mux.rs` (`Registry::by_ufrag`, `Session.addrs`): New WHIP/WHEP sessions are registered by ICE ufrag before any peer address is known, and a live session may hold multiple candidate 4-tuples or rebind NAT addresses, so naive `SO_REUSEPORT` 4-tuple hashing to isolated worker-local tables cannot locate new or migrated peers.

### Approach

1. **Ufrag-routed sharded UDP workers & zero-copy batching (`server/mux.rs` & `ice/agent.rs`)**:
   - Encode the owning worker index in each server-generated ICE ufrag (mirroring QUIC CID routing in `kuic-sock`), so any worker receiving a STUN binding request for an unknown 4-tuple parses the ufrag and forwards it straight to the owning worker without a global mutex.
   - Maintain a lock-free or per-worker 4-tuple fast-path table (updated when ICE learns or migrates a peer's `Session.addrs`, with cross-worker forwarding if kernel `SO_REUSEPORT` hashes a migrated 4-tuple onto a different worker) so steady-state SRTP/RTP packets route with zero global lock contention.
   - Read inbound bursts via `recvmmsg` into pooled slab `Bytes` buffers (eliminating per-datagram `data.to_vec()`) and flush outbound bursts via `sendmmsg` (falling back cleanly on platforms/simulators without `SO_REUSEPORT` or `recvmmsg`).
2. **Per-broadcast / per-rendition shared egress hub (`egress.rs`)**: Share one `follow_catalog` + per-rendition MoQ subscription + `moq-mux` container decode + codec bitstream framing (e.g. AVCC -> Annex B / VP8 / AV1 framing) across all WHEP viewers watching the same `(broadcast, rendition)`. Broadcast immutable refcounted framed media (`Bytes`) to attached sessions so *N* viewers spawn 0 duplicate MoQ/mux tasks and do 1x container/codec work instead of *N*x.
3. **Measure before/after**: Sweep WHEP fanout over broadcasts x viewers (reusing `rs/moq-webrtc/benches/webrtc_gateway.rs` and [moq-dev/moq#12753](https://github.com/moq-dev/moq/issues/12753)) including multi-candidate ICE joins and NAT rebind tests, reporting relay/gateway CPU and RAM per delivered frame across clean and bufferbloated paths, plus `just check`.

Public API: none. Wire: none.

## Related

- [Switch moq-webrtc to kodecs-webrtc with shared RTP packetization and NACK ring](/quest/0.24/webrtc-kodecs-shared-rtp-nack.md) - builds on this shared rendition hub to hoist RTP packetization and the 3,000-packet NACK ring
- [#12753](https://github.com/moq-dev/moq/issues/12753) - adds WebRTC fan-out benchmark sweeps
