# [M] Add seeded NAT/IP-rebind steps and TCP impairment mode to moq-shaper

## Goal

`rs/moq-shaper` supports (1) seeded client NAT/source-port rebind steps on UDP flows (simulating mid-call Wi-Fi↔5G handoffs and NAT rebinding without root or `netem`) and (2) a TCP impairment proxy mode (`--tcp` / `Shaper::bind_tcp`) sharing the exact same `Profile`, seed, `steps`, `rate`+`queue`, `--min-bytes` anti-bypass verification, and `--report`/`verify` contract, so [moq-dev/bench](https://github.com/moq-dev/bench) can benchmark MoQ (QUIC/WebTransport), WebRTC (UDP), and WebSocket (TCP) identically on macOS and Linux with zero elevated privileges. Non-goals: HTTP/TLS inspection, kernel `netem` wrappers, or breaking existing UDP CLI flags and `report.json` fields.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` on [voice-ai-bench](/quest/0.22.x/voice-ai-bench/README.md)): ✅ extend `rs/moq-shaper` with seeded NAT/IP-rebind steps and a TCP impairment mode sharing one `Profile`/seed/`--report`/`--min-bytes` anti-tamper engine rather than falling back to Linux-only `netem`/netns or omitting WebSocket from `m2`.

Implementation steps:

- **Seeded UDP NAT/source-port rebind steps (`rs/moq-shaper`):**
  - Add an optional `rebind = true` step action (or `rebind` event in `[[up.steps]]`) in the profile TOML schema and `Step` struct.
  - When a client's active flow crosses a `rebind` step `at`, transparently bind a fresh local forwarding socket (new ephemeral source port, or alternate loopback bind address when configured) toward `--target` while keeping the client-facing listener unchanged—forcing the server side to observe a realistic mid-utterance client address/port change without requiring OS network namespaces.
  - Record a `rebinds` counter in `Stats` / `report.json` and enforce in `Shaper::verify` that configured rebind steps actually acted on traffic (matching existing phase-verification invariants).
  - Add an end-to-end QUIC connection-migration test proving a `kuic` / `moq-net` session survives a mid-stream `rebind` step with zero lost application bytes, and a negative test proving a source-tuple-pinned UDP listener drops packets after `rebind`.
- **TCP impairment mode (`--tcp` / `Shaper::bind_tcp`):**
  - Add an additive `--tcp` CLI flag and `Shaper::bind_tcp` library API accepting the same `Setup` / `Profile` / `seed` / `--min-bytes` / `--report` contract.
  - Shape TCP streams cleanly at segment/chunk boundaries using the shared delay, jitter (in-order FIFO `gaussian`), rate-limit + tail-drop queue, and step-phase engine:
    - Model `loss` / queue overflow / blackout steps faithfully for TCP (e.g. pausing/stalling delivery for the modeled RTO/retransmission recovery window or closing/resetting on sustained outage/rebind, matching TCP's reliable in-order semantics without inventing fake packet corruption; document the exact deterministic TCP segment/stall model in `rs/moq-shaper/README.md` so `moq-dev/bench` can lock it in `voice-epoch-1`).
    - On a `rebind` step under `--tcp`, tear down the upstream/downstream TCP connection (matching real NAT/IP change breaking TCP 4-tuple state) and count the disconnect in `report.json`.
  - Enforce `--min-bytes` anti-bypass verification and `Shaper::verify` identically across UDP and TCP modes.
  - Add unit and real-socket integration tests covering TCP clean, rate-limited bufferbloat, burst blackout, `rebind` disconnect, `--min-bytes` failure on bypass, and deterministic seeded replay.
- Verify existing `rs/moq-shaper` tests, `moq-relay` drills, and `test/audio-quality` remain green.

Public API: additive `rebind` step field, `rebinds` report counter, `--tcp` CLI flag, and `Shaper::bind_tcp` in `rs/moq-shaper`. Wire: none.

## Required

- [Export moq-shaper in flake.nix and verify WebRTC ICE/UDP shaping](/quest/0.22.x/media-transport-bench/shaper-flake-and-ice.md) - builds on `--min-bytes` anti-bypass verification and Nix flake packaging

## Related

- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` Voice AI impairment profiles and WebSocket/roaming contenders
- [moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8) - `m2` IP-rebind word-loss and uplink prompt integrity grading
- [Wait for the peer CID before timing validation on a rebound kuic path](/quest/0.22.x/kuic-multipath-migration-gate.md) - `kuic` path rebinding correctness
