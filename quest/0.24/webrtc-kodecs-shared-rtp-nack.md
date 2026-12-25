# [L] Switch moq-webrtc to kodecs-webrtc with shared RTP payload NACK ring

## Goal

Migrate `rs/moq-webrtc` from upstream `str0m` to `moq-dev/kodecs`'s `kodecs-webrtc` fork, hoist RTP packetization and the 3,000-packet video NACK payload history into a shared per-rendition WHEP fanout ring holding immutable refcounted pre-SRTP `Bytes` payloads (1 × 3,000 shared payload buffers per rendition plus lightweight per-viewer SSRC/sequence/SRTP metadata instead of *N* × 3,000 payload copies, cutting ~3.6 GiB of duplicated video payload buffers at 1,000 viewers to ~3.6 MiB of shared payloads plus compact per-viewer index/crypto metadata and eliminating `request.payload.to_vec()`), and retire the five post-0.26 `str0m` workarounds tracked in [moq-dev/moq#13701](https://github.com/moq-dev/moq/issues/13701).

Non-goals: rewriting ICE/DTLS/SDP/BWE outside `kodecs-webrtc`; mutating or sealing shared `Bytes` in place across viewers (each viewer has its own SSRC, sequence space, and SRTP key); changing WHIP/WHEP HTTP or SDP contracts.

## Plan

Decided 2026-12-25 (maintainer, `/quest-plan` runtime 10x perf): ✅ fork `str0m` into `kodecs-webrtc` in `moq-dev/kodecs` ([moq-dev/kodecs#555](https://github.com/moq-dev/kodecs/issues/555)) rather than waiting on upstream `algesten/str0m` PRs or leaving *N* × 3,000-packet payload copies in `moq-webrtc` (rejected: upstream PR first with conditional fork; keeping per-viewer `str0m` NACK payload buffers).

### Traced baseline

- `rs/moq-webrtc/src/egress.rs:1190`: `dispatch()` calls `writer.write(..., request.payload.to_vec())`, copying every frame per viewer into `str0m`.
- `rs/moq-webrtc/src/session.rs:29, 1012`: Each WHEP session configures `EGRESS_SEND_BUFFER_VIDEO = 3000` packets (~3.6 MiB/viewer). Verified in `str0m 0.26.0` (`src/streams/send.rs:494, 1058`), `StreamTx::write_rtp` takes owned `Vec<u8>` and `handle_nack` reads a private per-session `rtx_cache`, forcing *N* copies of every packet in flight and *N* × 3,000 copies in NACK history.

### Approach

1. Replace `str0m` + `rind-str0m` in `Cargo.toml` / `rs/moq-webrtc/Cargo.toml` with `kodecs-webrtc` once [moq-dev/kodecs#555](https://github.com/moq-dev/kodecs/issues/555) publishes/lands, and delete the five post-0.26 workarounds listed in [moq-dev/moq#13701](https://github.com/moq-dev/moq/issues/13701) while keeping paused-clock DTLS-after-ICE tests passing.
2. Run RTP packetization **once per rendition** in the shared WHEP fanout hub, storing immutable pre-SRTP packetized `Bytes` payloads (and shared RTP header template fields) in a single shared 3,000-packet NACK payload ring per rendition.
3. Keep per-viewer SSRC, sequence/timestamp offset, and SRTP encryption state lightweight inside each WHEP session: on initial transmit or NACK retransmission, read the shared immutable pre-SRTP `Bytes` payload from the rendition ring, stamp the viewer's RTP header, and seal SRTP into a reusable per-worker/per-session TX scratch buffer before handing it to UDP send (zero `payload.to_vec()`, zero per-viewer 3,000-packet payload duplication, and zero mutation of shared `Bytes`).
4. Measure before/after WHEP fanout CPU and retained RAM (including per-viewer NACK metadata overhead) at 1, 16, 128, and 1,000 viewers on `rs/moq-webrtc/benches/webrtc_gateway.rs` (clean + bufferbloated) and run `just check`.

Public API: none (re-exported `str0m` types are internal to `moq-webrtc`). Wire: none.

## Waiting

- moq-dev/kodecs: [moq-dev/kodecs#555](https://github.com/moq-dev/kodecs/issues/555) (`kodecs-webrtc` fork of `str0m` with immutable refcounted pre-SRTP `Bytes` payloads, shared payload NACK ring lookup with per-viewer SRTP sealing, and post-0.26 fixes) lands and is consumable from `moq`.

## Required

- [Shard moq-webrtc UDP demux and share MoQ/codec framing across WHEP viewers](/quest/0.24/webrtc-sharded-udp-and-shared-framing.md) - establishes the shared per-rendition WHEP hub that this quest hoists RTP packetization and the shared NACK payload ring into

## Related

- [#13701](https://github.com/moq-dev/moq/issues/13701) - post-0.26 `str0m` workarounds retired when switching to `kodecs-webrtc`
- [#12753](https://github.com/moq-dev/moq/issues/12753) - WebRTC fan-out benchmark coverage
