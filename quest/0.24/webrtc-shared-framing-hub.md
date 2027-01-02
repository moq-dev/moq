# [M] Share MoQ subscription and codec framing across WHEP viewers in moq-webrtc

## Goal

Eliminate *N*x MoQ/mux task multiplication in `rs/moq-webrtc/src/egress.rs` by hoisting broadcast catalog following, MoQ track subscription, and `moq-mux` container/codec bitstream framing (AVCC -> Annex B, VP8, AV1) to one shared per-broadcast / per-rendition fanout hub broadcasting immutable refcounted framed media (`Bytes`) to WHEP viewers with matching subscriber and reference scopes.

Non-goals: sharding UDP demux in `server/mux.rs` (split into parallel [webrtc-sharded-udp.md](/quest/0.24/webrtc-sharded-udp.md)), replacing `str0m` or sharing RTP packetization / NACK history across viewers (owned by [webrtc-adopt-kodecs.md](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md)), or changing WHIP ingest semantics or WebRTC public HTTP/SDP APIs.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ split unblocked `moq-webrtc` server/fanout fixes from the shared NACK ring upgrade so they land without waiting on upstream.

Split 2026-12-28 (`/quest-plan` parallelism audit) out of `[L]` `webrtc-sharded-udp-and-shared-framing.md`: `egress.rs` framing sharing has zero dependency on `server/mux.rs` UDP sharding and is the sole prerequisite for [webrtc-adopt-kodecs.md](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md), so splitting lets both run in parallel.

### Traced baseline

- `rs/moq-webrtc/src/egress.rs:148-228`: Every WHEP viewer constructs its own `EgressSource`, spawning 4 tasks (`follow_catalog` + 2 `Pump`s + `Session`) and 2 `mpsc::channel(64)` queues, independently subscribing to MoQ and decoding `moq-mux` containers and H.264/VP8/AV1 framing per viewer.

### Approach

1. In `rs/moq-webrtc/src/egress.rs`, share catalog following, track subscription, container decoding and codec framing only for the same resolved broadcast identity, rendition and effective subscriber and reference origin scopes (including roots and grants). Resolve each request through its own `whep::accept` origins before attaching. A relative path alone cannot identify a hub.
2. Fan out immutable framed `Bytes` with bounded per-viewer lag. Detach viewers when their access ends and release the hub when the last viewer leaves. Recheck both scopes on broadcast or reference changes before sharing frames.
3. Test two distinct roots serving different media at `cam` on one server. Each viewer must receive only its own frames. Verify that a narrower reference scope cannot receive a sibling rendition through a wider viewer’s hub. Check that equivalent scopes still share a single subscription and framing pass.
4. **Physics floor & verification**: Per-broadcast/rendition MoQ subscription and codec framing work must be O(1) with viewer count (0 extra MoQ tasks, 0 extra container/bitstream copies per added viewer; incremental per-viewer CPU bounded strictly by RTP/SRTP egress). Sweep WHEP fanout across broadcasts and viewers using `rs/moq-webrtc/benches/webrtc_gateway.rs` and [#12753](https://github.com/moq-dev/moq/issues/12753). Report gateway CPU, allocations/frame, viewers/core, and RAM per delivered frame on clean and bufferbloated paths against the O(1)-framing floor. Run `just check` and `just test interop --all`.

Public API: none. Wire: none.

## Related

- [Shard moq-webrtc UDP demux with ufrag-routed workers and batched I/O](/quest/0.24/webrtc-sharded-udp.md) - parallel `server/mux.rs` UDP sharding quest
- [Replace str0m with kodecs-webrtc and shared RTP NACK ring in moq-webrtc](/quest/0.24/rattle-gateways/webrtc-adopt-kodecs.md) - builds on this shared rendition hub to replace `str0m` with `kodecs-webrtc` and hoist RTP packetization and the NACK ring
- [#12753](https://github.com/moq-dev/moq/issues/12753) - adds WebRTC fan-out benchmark sweeps
