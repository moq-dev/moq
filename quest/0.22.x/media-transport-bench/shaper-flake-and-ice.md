# [S] Export moq-shaper in flake.nix and verify WebRTC ICE/UDP shaping

## Goal

`nix build .#moq-shaper` (and the workspace overlay) exports the `moq-shaper`
binary so external consumers such as
[moq-dev/bench](https://github.com/moq-dev/bench) can pin it directly as a Nix
flake input, and `rs/moq-shaper` has an integration test proving bidirectional
WebRTC ICE/DTLS/SRTP UDP flows pass through it with accurate per-direction
packet/byte counters and non-bypass verification (`--min-bytes` / report
invariants).

## Plan

Decided 2026-12-17 (maintainer, `/quest-plan` on
[media-transport-bench](/quest/0.22.x/media-transport-bench/README.md)): ✅
export `moq-shaper` via `flake.nix` so `moq-dev/bench` reuses one seeded
impairment relay across both MoQ (QUIC/WebTransport) and WebRTC (Chrome P2P,
Pion, `str0m`, LiveKit, mediasoup) without root privileges or `netem`, and
harden `moq-shaper`'s exit verification so agents cannot silently run
unimpaired benchmarks when ICE/WebRTC or a fallback transport bypasses the
shaper.

Implementation steps:

- Export `moq-shaper` in `flake.nix` alongside `moq` and `moq-relay` (both in
  the overlay and `packages.<system>.moq-shaper`) and verify `nix build
  .#moq-shaper` succeeds cleanly on Linux and macOS.
- Add an optional `--min-bytes <N>` (or per-direction `--min-up-bytes` /
  `--min-down-bytes`) flag on `moq-shaper` (off by default so existing drills
  and `test/audio-quality` keep their current behavior) that fails `verify`
  nonzero at exit when the shaped direction carried fewer UDP payload bytes
  than the floor, catching silent shaper bypass (e.g. signaling-only traffic
  hitting the shaper while media took a direct loopback candidate or TCP
  fallback). Document it in `rs/moq-shaper/README.md`.
- Add a real-socket integration test in `rs/moq-shaper` (or `rs/moq-webrtc`
  using `moq-shaper` as a dev-dependency) establishing a real bidirectional
  WebRTC session (`str0m` ↔ `str0m` with ICE/DTLS/SRTP over a single-port UDP
  mux whose SDP candidate points at `moq-shaper`'s listen address) under an
  impaired profile, asserting that media flows cleanly, `Shaper::verify` passes,
  and `report.json` records expected `up`/`down` bytes, delays, and drops.
- Verify the existing `moq-shaper` CLI tests and `test/audio-quality` remain
  green.

Public API: additive CLI flag on `moq-shaper` and new `flake.nix` package
output (`moq-shaper`). Wire: none.

## Related

- [moq-dev/bench#1](https://github.com/moq-dev/bench/issues/1) - anti-tamper shaper enforcement in `moq-dev/bench`
- [moq-dev/bench#3](https://github.com/moq-dev/bench/issues/3) - dual 1:1 impairment suite orchestrator
- [moq-dev/bench#5](https://github.com/moq-dev/bench/issues/5) - WebRTC adapters routed through `moq-shaper`
