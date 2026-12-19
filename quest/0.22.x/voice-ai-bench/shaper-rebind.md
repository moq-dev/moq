# [S] Add seeded UDP NAT/IP-rebind steps to moq-shaper

## Goal

`rs/moq-shaper` supports seeded client NAT/source-port rebind steps (`rebind = true` on `[[up.steps]]`) that rotate the forwarding socket's local address/port toward `--target` mid-run while keeping the client-facing listener unchanged—simulating realistic Wi-Fi↔5G handoffs and NAT rebinding for UDP transports (QUIC/MoQ and WebRTC) on macOS and Linux with zero elevated privileges, recorded in `report.json` and enforced by `Shaper::verify`. Non-goals: adding a userspace TCP proxy to `rs/moq-shaper` (WebSocket/TCP contenders are impaired at the IP/packet layer via Linux `netem`/netns in `moq-dev/bench` so kernel TCP congestion control and loss recovery execute honestly), HTTP/TLS inspection, or breaking existing CLI flags and `report.json` fields.

## Plan

Decided 2026-12-18 (maintainer, `/quest-plan` on [voice-ai-bench](/quest/0.22.x/voice-ai-bench/README.md), narrowed after Round 1 review): ✅ add seeded UDP NAT/source-port rebind steps to `rs/moq-shaper` and keep `moq-shaper` strictly a UDP datagram relay—never a split-TCP proxy with synthetic RTO stalls.

Implementation steps:

- **Profile & step schema (`rs/moq-shaper`):**
  - Add an optional `rebind = true` step field in `Step` and the profile TOML schema (`[[up.steps]]`). Refuse a step that specifies neither a knob change nor `rebind = true` (preserving the existing no-op step rejection).
  - When a client's active flow crosses a `rebind` step `at`, transparently bind a fresh local forwarding UDP socket (new ephemeral source port, or alternate loopback IP when configured) toward `--target` and retire the old forwarding socket once drained (or immediately after cutover, matching real NAT rebinding), keeping the client-facing `--listen` socket unchanged.
  - Record a `rebinds` counter in `Stats` / `report.json` (defaulting to `0` when unused) and extend `Shaper::verify` to fail nonzero when a profile configures `rebind` steps but no flow crossed them.
  - Document `rebind` steps and `rebinds` reporting in `rs/moq-shaper/README.md`.
- **Verification:**
  - Real-socket QUIC connection-migration integration test proving a `kuic` / `moq-net` session survives a mid-stream `rebind` step with zero lost application bytes and `Shaper::verify` passing (`rebinds >= 1`).
  - Negative real-socket UDP test proving a source-tuple-pinned UDP peer observes the new source port/address and rejects or drops post-rebind packets unless it migrates.
  - Verify existing `rs/moq-shaper` tests, `moq-relay` drills, and `test/audio-quality` remain green.

Public API: additive `rebind` step option and `rebinds` report counter in `rs/moq-shaper`. Wire: none.

## Required

- [Export moq-shaper in flake.nix and verify WebRTC ICE/UDP shaping](/quest/0.22.x/media-transport-bench/shaper-flake-and-ice.md) - builds on `--min-bytes` anti-bypass verification and Nix flake packaging

## Related

- [moq-dev/bench#9](https://github.com/moq-dev/bench/issues/9) - `m2` Voice AI impairment profiles and roaming contenders
- [moq-dev/bench#8](https://github.com/moq-dev/bench/issues/8) - `m2` IP-rebind word-loss grading
- [Wait for the peer CID before timing validation on a rebound kuic path](/quest/0.22.x/kuic-multipath-migration-gate.md) - `kuic` path rebinding correctness
