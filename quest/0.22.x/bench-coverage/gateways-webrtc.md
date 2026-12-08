# [M] Benchmark moq-webrtc WHIP ingest, WHEP fanout, and handshake bursts on swole and simulated UDP

## Goal

`rs/moq-webrtc` accepts a `test-support` simulated UDP socket backed by the
seeded `driver::sim::Network` and has deterministic `swole` benchmarks
measuring WHIP ingest throughput, WHEP multi-viewer fanout over clean and
bufferbloated seeded links, and SDP/ICE/DTLS session setup bursts (including
`retained_bytes` after teardown), wired into Nightly (`sh/gh/nightly.sh`).

Non-goals: browser WebRTC interop, optimizing `moq-webrtc`, or changing public
signaling/SDP APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ refactor `moq-webrtc`'s UDP
media socket behind an internal / `test-support` simulated UDP adapter so
benchmarks run deterministically on the shared seeded `Network` (with
`SIM_SEED` override), wired into Nightly (splitting a dedicated `rust-gateways`
Nightly leg in `sh/gh/nightly.sh` and `.github/workflows/nightly.yml` if adding
gateway targets pushes `rust-extra` near its 1-hour paired budget).

`rs/moq-webrtc` currently has zero benchmarks despite driving sans-IO `str0m`
in-process against a relay's shared origin at high publisher and viewer counts.

Implementation steps:

- **Simulated UDP adapter (`test-support` only):** abstract `server/mux.rs`
  (and client UDP I/O) over an internal async UDP socket trait implemented by
  `tokio::net::UdpSocket` in production and by `driver::sim::Network`'s raw
  UDP socket under `test-support`, with zero public API change.
- **WHIP ingest (`whip_ingest`):** sweep concurrent ingest sessions (1, 8, 32)
  x payload profile (audio-only 50 fps, 720p30 video + audio) over clean and
  bufferbloated seeded links into a `moq-net` broadcast, verifying complete
  frame delivery and monotonic timestamps.
- **WHEP fanout (`whep_fanout`):** sweep broadcasts (1, 4) x WHEP viewers per
  broadcast (1, 16, 64) reading from a `moq-net` origin through `egress.rs`
  and `rate.rs` over clean and bufferbloated seeded paths, verifying delivered
  RTP counts and reporting simulated latency/drop `swole::Counter`s.
- **Session setup & teardown (`session_setup`):** SDP answer generation and
  ICE/DTLS establishment across concurrent offers (1, 16, 64) on the seeded
  network, plus a `retained_bytes` check confirming closed sessions release
  state.
- Register targets in `rs/moq-webrtc/Cargo.toml` and wire into Nightly.

Public API: none (simulated UDP adapter stays behind `test-support`). Wire: none.

## Required

- [Build a shared seeded network-simulation swole benchmark harness](/quest/0.22.x/bench-coverage/sim-harness.md) - provides the raw UDP mode on `driver::sim::Network`, `SIM_SEED` override, and `swole::Counter` metrics
