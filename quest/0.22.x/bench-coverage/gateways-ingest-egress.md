# [M] Benchmark moq-rtmp, moq-srt (on simulated UDP), and moq-rtsp TCP ingest on swole

## Goal

`rs/moq-srt` runs both its UDP socket and its internal connection/listener
tasks on `kio`'s simulator under `test-support` (backed by the shared seeded
UDP network), and `rs/moq-srt` (`srt_gateway`), `rs/moq-rtmp` (`rtmp_gateway`),
and `rs/moq-rtsp` (`rtsp_ingest`, TCP interleaved ingest) each have
workspace-unique `swole` benchmarks measuring throughput, CPU, and allocations
across stream counts and media profiles, wired into Nightly
(`sh/gh/nightly.sh`).

Non-goals: adding RTSP UDP or RTSP egress support (the crate only supports TCP
interleaved ingest), optimizing the gateways, testing external encoders
(FFmpeg/OBS), or changing public gateway APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ refactor `moq-srt`'s UDP
socket and task spawning (`rs/moq-srt/src/srt.rs`, `server.rs`, which already
drive sans-IO `kodecs_srt` on `kio::clock`) behind internal / `test-support`
adapters so SRT benchmarks run deterministically inside
`kio::clock::sim::run_seeded` on the shared seeded UDP network under
bufferbloat and jitter, and wire all three gateway crates' `swole` benches into
Nightly (sharing a `rust-gateways` leg with `moq-webrtc` if `rust-extra` nears
1 hour).

All three crates currently have zero benchmarks despite embedding directly into
relays and ingest pipelines.

Add workspace-unique `swole::bench` targets:

- **`rs/moq-srt/benches/srt_gateway.rs`:**
  - Abstract `rs/moq-srt/src/srt.rs`'s `UdpSocket` and internal `tokio::spawn`
    calls (`srt.rs`, `server.rs`) behind internal / `test-support` socket and
    spawner adapters so SRT listeners and connections execute inside
    `kio::clock::sim::run_seeded` on the protocol-agnostic seeded UDP network
    without pulling `moq-tokio` into `moq-srt`.
  - Sweep MPEG-TS over SRT ingest and egress across concurrent streams (1, 8,
    32) x link profile (clean vs bufferbloated/jittered seeded path) and
    plaintext vs encrypted passphrase, reporting simulated latency, retransmit,
    and drop `swole::Counter`s and verifying decoded group/frame completeness.
- **`rs/moq-rtmp/benches/rtmp_gateway.rs`:**
  - Ingest (`rtmp_ingest`): FLV/RTMP streams over in-memory/loopback byte
    streams into `moq-net` broadcasts, swept over concurrent streams (1, 8, 32)
    x payload profile (audio-only, 720p30 H.264+AAC).
  - Egress (`rtmp_play`): `moq-net` broadcast fanned out to RTMP play clients,
    swept over broadcasts (1, 4) x players per broadcast (1, 16, 64).
  - Verify delivered frame counts and payload digests on both paths.
- **`rs/moq-rtsp/benches/rtsp_ingest.rs`:**
  - Multi-camera RTSP/RTP TCP interleaved ingest against `fake.rs` server
    fixtures (matching `moq-rtsp`'s supported TCP interleaved ingest surface),
    swept over concurrent camera feeds (1, 8, 32) x frame size, verifying
    complete MoQ track output.
- Register each unique `[[bench]]` target (`srt_gateway`, `rtmp_gateway`,
  `rtsp_ingest`) in its crate's `Cargo.toml` and wire into Nightly.

Public API: none (simulated UDP and spawner adapters stay behind
`test-support`). Wire: none.

## Required

- [Build a shared seeded network-simulation swole benchmark harness](/quest/0.22.x/bench-coverage/sim-harness.md) - provides the protocol-agnostic seeded UDP network, `KIO_SIM_SEED` runner, and `swole::Counter` metrics
