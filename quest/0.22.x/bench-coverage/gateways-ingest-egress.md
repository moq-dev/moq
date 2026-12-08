# [M] Benchmark moq-rtmp, moq-srt (on simulated UDP), and moq-rtsp ingest and egress on swole

## Goal

`rs/moq-srt` accepts a `test-support` simulated UDP socket backed by the
seeded `driver::sim::Network`, and `rs/moq-rtmp`, `rs/moq-srt`, and
`rs/moq-rtsp` each have `swole` benchmarks measuring ingest and egress
throughput, CPU, and allocations across stream counts and media profiles,
wired into Nightly (`sh/gh/nightly.sh`).

Non-goals: optimizing the gateways, testing external encoders (FFmpeg/OBS), or
changing public gateway APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ refactor `moq-srt`'s UDP
socket (`rs/moq-srt/src/srt.rs`, which already drives sans-IO `kodecs_srt` on
`kio::clock`) behind an internal / `test-support` simulated UDP adapter so SRT
benchmarks run deterministically on the shared seeded `Network` under
bufferbloat and jitter, and wire all three gateway crates' `swole` benches into
Nightly (sharing a `rust-gateways` leg with `moq-webrtc` if `rust-extra` nears
1 hour).

All three crates currently have zero benchmarks despite embedding directly into
relays and ingest pipelines.

Add `swole::bench` targets:

- **`rs/moq-srt/benches/gateway.rs`:**
  - Abstract `rs/moq-srt/src/srt.rs`'s `UdpSocket` behind an internal async UDP
    socket trait implemented by `tokio::net::UdpSocket` in production and
    `driver::sim::Network`'s raw UDP socket under `test-support`.
  - Sweep MPEG-TS over SRT ingest and egress across concurrent streams (1, 8,
    32) x link profile (clean vs bufferbloated/jittered seeded path) and
    plaintext vs encrypted passphrase, reporting simulated latency, retransmit,
    and drop `swole::Counter`s and verifying decoded group/frame completeness.
- **`rs/moq-rtmp/benches/gateway.rs`:**
  - Ingest (`rtmp_ingest`): FLV/RTMP streams over in-memory/loopback byte
    streams into `moq-net` broadcasts, swept over concurrent streams (1, 8, 32)
    x payload profile (audio-only, 720p30 H.264+AAC).
  - Egress (`rtmp_play`): `moq-net` broadcast fanned out to RTMP play clients,
    swept over broadcasts (1, 4) x players per broadcast (1, 16, 64).
  - Verify delivered frame counts and payload digests on both paths.
- **`rs/moq-rtsp/benches/ingest.rs`:**
  - Multi-camera RTSP/RTP ingest (interleaved TCP and UDP) against `fake.rs`
    server fixtures, swept over concurrent camera feeds (1, 8, 32) x frame
    size, verifying complete MoQ track output.
- Register `[[bench]]` targets in each crate's `Cargo.toml` and wire into
  Nightly.

Public API: none (simulated UDP adapter stays behind `test-support`). Wire: none.

## Required

- [Build a shared seeded network-simulation swole benchmark harness](/quest/0.22.x/bench-coverage/sim-harness.md) - provides the raw UDP mode on `driver::sim::Network`, `SIM_SEED` override, and `swole::Counter` metrics
