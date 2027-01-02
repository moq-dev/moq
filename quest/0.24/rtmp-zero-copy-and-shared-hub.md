# [M] Zero-copy RTMP FLV bypass and shared RTMP play framing hub

## Goal

After [kodecs-flv.md](/quest/0.24/kodecs-flv.md) lands, eliminate the double-copy FLV header wrap/unwrap round-trip on `moq-rtmp` ingest and egress (`rs/moq-rtmp/src/flv.rs`, FLV framing moved to `kodecs-flv` / `rs/moq-mux/src/container/flv`) and hoist RTMP play egress onto one shared per-broadcast/per-variant framing hub (keyed by resolved broadcast identity, origin scope, negotiated codec selection, `capsEx` multitrack mode, and delay), pushing `moq-rtmp` ingest and multi-viewer play toward the hardware floor of 0 payload copies in userspace and O(1) framing across compatible viewers.

Non-goals: adopting `kodecs-flv` itself (prerequisite [kodecs-flv.md](/quest/0.24/kodecs-flv.md)); adopting vectored `kodecs-rtmp::Io` TX (owned by [kodecs-rtmp-vectored-tx.md](/quest/0.24/kodecs-rtmp-vectored-tx.md)); rewriting RTMP gateway state machines in Rattle (tracked in [rtmp-rtsp-srt-bridges.md](/quest/0.24/rattle-gateways/rtmp-rtsp-srt-bridges.md)); changing RTMP wire output or breaking published `moq-rtmp` public APIs.

## Plan

Decided 2027-01-01 (maintainer, `/quest-plan` root causes & physics limits): ✅ plan a dedicated `[M]` quest in `0.24` addressing the two payload copies and N× per-viewer muxing explicitly excluded as Non-goals in [kodecs-rtmp-vectored-tx.md](/quest/0.24/kodecs-rtmp-vectored-tx.md), sequenced behind [kodecs-flv.md](/quest/0.24/kodecs-flv.md) so tag-level zero-copy FLV APIs are built cleanly on `kodecs-flv` rather than on code being deleted from `rs/moq-mux`.

### Verified baseline

- **Ingest (`rs/moq-rtmp/src/flv.rs:51-99`, `rs/moq-mux/src/container/flv/import.rs:94`)**: `flv::import` allocates a fresh `BytesMut::with_capacity(11 + body.len() + 4)` and copies the entire RTMP media body just to synthesize an 11-byte FLV tag header + 4-byte trailer, passes `&[u8]` to `moq_mux::container::flv::Import::decode`, which copies it a second time into its own `BytesMut` only to strip the 11-byte header it just created.
- **Egress (`rs/moq-rtmp/src/flv.rs:118-174`, `rs/moq-rtmp/src/server.rs:1227-1246`)**: Every RTMP play viewer creates an independent MoQ subscription, runs its own `FlvExport` (copy #1 into an FLV byte stream), and feeds `TagReader::push` (`self.buf.extend_from_slice(bytes)`, copy #2) just to strip the FLV framing back into RTMP messages. Crucially, `server.rs:1227-1246` builds each player's export from its negotiated codec selection, `capsEx` multitrack capability bit, and caller `delay`.

### Physics floor & approach

- **Hardware floor**: 0 userspace payload copies on ingest (incoming RTMP `Bytes` -> MoQ frame `Bytes` directly) and egress (MoQ frame `Bytes` -> shared framed RTMP message `Bytes` -> vectored socket write), with O(1) MoQ subscription and codec framing work shared across N compatible viewers (per-viewer cost bounded by socket write + chunk header framing, approaching TCP/TLS NIC bandwidth per core).
- **Implementation**:
  1. **Direct tag-level FLV ingest/egress on `kodecs-flv`**: Coordinate with `kodecs-flv` (filing/landing a small upstream tag-level API if `kodecs-flv` only exposes byte-stream framing) so `rs/moq-rtmp/src/flv.rs` passes/receives `(tag_type, timestamp, Bytes)` directly with zero synthetic 11-byte FLV header wrap and zero `TagReader` copy/unwrap.
  2. **Shared RTMP play framing hub**: Hoist RTMP play egress onto a shared hub keyed by `(resolved broadcast identity, effective subscriber & reference origin scope, negotiated codec selection, capsEx multitrack flag, caller delay)` broadcasting immutable refcounted RTMP messages (`Bytes`) to attached viewers with bounded per-viewer lag and clean teardown when the last viewer leaves.
  3. **Isolation & negotiation tests**: Verify (a) two distinct roots serving different media at the same relative path stay isolated, and (b) a classic single-track FLV player and an enhanced `capsEx` multitrack player (and players with different negotiated codecs or `delay`) watching the same broadcast never share incompatible framing and both receive playable media.
  4. **Verify**: Add a paired multi-viewer RTMP benchmark (`rs/moq-rtmp/benches/`) sweeping 1..100 viewers and reporting instructions/frame, allocations/frame, and Gbps/core before and after; run `just rs fast moq-rtmp`, `just rs fast moq-mux`, `just test interop --changed origin/main`, and `just ci`.

Public API: none (or strictly additive internal tag-level helper). Wire: none.

## Required

- [Adopt kodecs-flv in moq-mux](/quest/0.24/kodecs-flv.md) - moves FLV container framing into `kodecs-flv` so zero-copy tag-level APIs build on the kept crate rather than deleted `rs/moq-mux` code

## Related

- [Adopt vectored kodecs-rtmp::Io TX in moq-rtmp](/quest/0.24/kodecs-rtmp-vectored-tx.md) - pairs zero-copy RTMP message framing with vectored socket TX
- [Share MoQ subscription and codec framing across WHEP viewers in moq-webrtc](/quest/0.24/webrtc-shared-framing-hub.md) - sibling shared egress hub pattern and origin-scope isolation invariant
- [Rewrite moq-rtmp, moq-rtsp, and moq-srt bridge state machines in native Rattle](/quest/0.24/rattle-gateways/rtmp-rtsp-srt-bridges.md) - future Rattle bridge state-machine migration
