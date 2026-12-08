# [M] kuic sends adaptive ACK_FREQUENCY frames after Startup

## Goal

`kuic` sends adaptive `ACK_FREQUENCY` frames (`draft-ietf-quic-ack-frequency-14`) once a path leaves Startup, scaling the peer's ack-eliciting threshold with `cwnd` while keeping `max_ack_delay` bounded, so relays and native senders cut RX ACK packet and decrypt load on egress fan-out and relay-to-relay links without adding tail-loss latency. Peers that do not advertise `min_ack_delay` are unaffected, and live-media pacing is unchanged.

## Plan

Decided 2026-12-08 (maintainer, `/quest-plan`): ✅ adaptive sender-driven `ACK_FREQUENCY` on by default internally in `kuic`, with no new public config knob (rejected: relay-to-relay links only; exposing a public `ack_frequency` knob on `kuic::transport::Config`; opt-in off by default; drop).

Today `kuic` always advertises `min_ack_delay`, honors peer `ACK_FREQUENCY` requests, and sends `IMMEDIATE_ACK` on loss/MTU/path probes, while `kongest`'s BBR3/KBR already consumes `Controller::on_ack_frequency_update` (`rs/kongest/src/bbr3/mod.rs`). However, `transport::Config::ack_frequency` is `pub(crate)` and defaults to `None`, so relays never send `ACK_FREQUENCY` frames and every viewer ACKs every 2 packets on egress fan-out.

Guidance:

- Keep `transport::Config::ack_frequency` crate-private so existing internal tests can keep injecting explicit `ack_frequency::Config` overrides, and run the adaptive policy by default whenever `ack_frequency` is `None` and the peer advertised `min_ack_delay`.
- Stay at the RFC 9000 default during Startup (no `ACK_FREQUENCY` frame before Startup exits, so initial bandwidth and RTT discovery keep 1-in-2 feedback). Once out of Startup, compute `ack_eliciting_threshold` from `cwnd` (for example `floor(cwnd / (4 * mtu))`, clamped to `1..=10`, following `draft-ietf-quic-ack-frequency-14` section 8 and QUICHE/mvfst practice), cap `requested_max_ack_delay` at `min(rtt / 4, 25 ms)` raised to `peer.min_ack_delay` so small audio and delta bursts do not stall loss recovery, and set `reordering_threshold` to the path's adapted `path.reordering` so out-of-order packets the sender already tolerates do not trigger immediate ACKs.
- Rate-limit updates with hysteresis so `ACK_FREQUENCY` frames never chatter per RTT: emit a fresh frame only when the target threshold changes materially (for example by at least 2 packets or dropping back to 1), when the target `max_ack_delay` changes significantly (for example by more than 25%), or when `path.reordering` rises. Avoid sending a redundant threshold-1 frame when the peer is already at its default.
- Keep `controller.on_ack_frequency_update(threshold, max_ack_delay)` wired so BBR3/KBR's `offload_budget` matches the requested ACK rate.
- Check interop against pinned `quic-interop` peers (including Chrome/quiche and quicly, noting quicly's draft-00 tolerance interpretation in `rs/kuic/README.md`: for `T >= 2` quicly ACKs every `T` packets instead of `T + 1`, which is harmless as long as we do not spam `T = 1`). Update `rs/kuic/README.md` to document the production adaptive sender.
- Verify on the seeded sim (bufferbloat media egress, bulk transfer, sparse audio/keyframe bursts, and a reordering path) measuring RX ACK packet count, queuing delay, and tail-loss recovery latency, plus a `moq-bench` / relay egress measurement showing RX ACK pps and CPU before vs after, and `just bench-kuic count` per `rs/kuic/AGENTS.md`.

Public API: none. Wire: none (existing `draft-ietf-quic-ack-frequency-14` frames, sent only to peers advertising `min_ack_delay`).

## Related

- [Reduce ACK packet count with configurable max_ack_delay and tail-room piggybacking](/quest/m3/quic-ack-packing-and-pto-duplication.md) - cuts standalone ACKs sent by the local receiver
- [kuic's ACK_FREQUENCY Reordering Threshold follows the adapted packet threshold](/quest/m4/ack-frequency-reordering.md) - covers explicit `ack_frequency::Config` overrides
- [Connection IDs and ack frequency per path](/quest/m3/quic-multipath/path-cids.md) - scopes `ACK_FREQUENCY` bookkeeping per path on multipath
