# [M] Benchmark moq-webrtc WHIP ingest, WHEP fanout, and handshake bursts on swole and simulated UDP

## Goal

`rs/moq-webrtc` runs both its UDP media I/O and its internal gateway tasks on
`kio`'s simulator under `test-support` (backed by the shared seeded UDP
network), and has deterministic `swole` benchmarks
(`rs/moq-webrtc/benches/webrtc_gateway.rs`) measuring WHIP ingest throughput
(including capped-ingest rate metering), WHEP multi-viewer fanout over clean
and bufferbloated seeded links, and SDP/ICE/DTLS session setup bursts
(including `retained_bytes` after teardown), wired into Nightly
(`sh/gh/nightly.sh`).

Non-goals: browser WebRTC interop, optimizing `moq-webrtc`, or changing public
signaling/SDP APIs.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ refactor `moq-webrtc`'s UDP
media socket and internal task spawning behind internal / `test-support`
adapters so benchmarks run deterministically inside `kio::clock::sim::run_seeded`
on the shared seeded network (with `KIO_SIM_SEED` override), wired into
Nightly (splitting a dedicated `rust-gateways` Nightly leg in
`sh/gh/nightly.sh` and `.github/workflows/nightly.yml` if adding gateway
targets pushes `rust-extra` near its 1-hour paired budget).

`rs/moq-webrtc` currently has zero benchmarks despite driving sans-IO `str0m`
in-process against a relay's shared origin at high publisher and viewer counts.

Implementation steps:

- **Simulator-ready socket and task spawning (`test-support` only):** abstract
  `server/mux.rs` (and client UDP I/O) over an internal async UDP socket trait
  implemented by `tokio::net::UdpSocket` in production and the shared seeded
  UDP socket under `test-support`, and route gateway task spawns (such as
  `egress.rs` and `ice/wire.rs`) through `kio` / an internal spawner so tasks
  execute inside `kio::clock::sim::run_seeded` without requiring a Tokio
  reactor. Zero public non-`test-support` API change.
- **WHIP ingest (`whip_ingest`):** sweep concurrent ingest sessions (1, 8, 32)
  x payload profile (audio-only 50 fps, 720p30 video + audio, plus a capped
  ingest variant exercising `rate.rs`) over clean and bufferbloated seeded
  links into a `moq-net` broadcast, verifying complete frame delivery and
  monotonic timestamps.
- **WHEP fanout (`whep_fanout`):** sweep broadcasts (1, 4) x WHEP viewers per
  broadcast (1, 16, 64) reading from a `moq-net` origin through `egress.rs`
  over clean and bufferbloated seeded paths, verifying delivered RTP counts
  and reporting simulated latency/drop `swole::Counter`s.
- **Session setup & teardown (`session_setup`):** SDP answer generation and
  ICE/DTLS establishment across concurrent offers (1, 16, 64) on the seeded
  network, plus a `retained_bytes` check confirming closed sessions release
  state.
- Register `[[bench]] name = "webrtc_gateway"` in `rs/moq-webrtc/Cargo.toml`
  and wire into Nightly.

Public API: none (simulated UDP and spawner adapters stay behind
`test-support`). Wire: none.

## Required

- [Build a shared seeded network-simulation swole benchmark harness](/quest/0.22.x/bench-coverage/sim-harness.md) - provides the protocol-agnostic seeded UDP network, `KIO_SIM_SEED` runner, and `swole::Counter` metrics
