# [M] Reduce ACK packet count with configurable max_ack_delay and tail-room piggybacking

## Goal

`kuic` emits far fewer standalone ACK packets as a receiver, trading `max_ack_delay - 25 ms` on the first PTO of an isolated lost tail (each backed-off PTO doubles it): local `max_ack_delay` (default 50 ms) is configurable, ACKs reserve tail room to piggyback onto outgoing `STREAM` packets once `max_ack_delay / 2` has elapsed (sending a dedicated ACK at `max_ack_delay`, and immediately on loss or ECN CE), `SendBuffer::fit` uses the exact length varint size instead of subtracting 8 bytes, and ACK delay uses `self.arrival` rather than loop `now`. PTO probes already re-send the oldest in-flight `STREAM` data instead of falling back to `PING` ([moq-dev/moq#9453](https://github.com/moq-dev/moq/pull/9453)), but that changes what a probe carries, not when it fires: application-data PTO adds the peer's `max_ack_delay` (`connection/mod.rs`, `ack_frequency.rs`), so advertising 50 ms fires the first probe for an isolated lost tail 25 ms later. That is the 2026-11-26 decision's accepted cost; a backed-off PTO multiplies the peer's ACK delay too (`rs/kuic/src/connection/mod.rs:2685`, `:2711`), so a lost first probe flight costs another 50 ms. The sim measures recovery with and without the first probe flight lost, beside the packet-count savings (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707)).

## Plan

Decided 2026-11-26 (maintainer, `/quest-plan` of the `kuic` audit + packet-count optimization):

- ✅ Goal confirmed: cut UDP packet and RX/TX CPU cost via configurable `max_ack_delay` / `ack_eliciting_threshold` and tail-room ACK piggybacking without hurting live-media tail-loss recovery (rejected: piggybacking only with 25 ms default; drop).
- ✅ Default `max_ack_delay = 50 ms` (configurable), reserve tail room to piggyback ACKs at `max_ack_delay / 2`, pair with PTO `STREAM` duplication so +25 ms `max_ack_delay` doesn't cost an extra full RTT on tail loss, and expose `ack_eliciting_threshold` keeping its default at `1` (rejected: keeping 25 ms default; raising default `ack_eliciting_threshold` to 10/cwnd-scaled now).
- Additive config field on `#[non_exhaustive] pub struct transport::Config` + internal packet-packing and PTO improvements. Moved from `m1` to `m3` on 2026-11-28, since it need not block `0.22.0`.

Amended 2026-12-08 (maintainer, `/quest-plan`): ✅ drop the public `ack_eliciting_threshold` knob and sender-side `ack_frequency.rs` clamp change from this quest; sender-driven adaptive `ACK_FREQUENCY` (cwnd-scaled after Startup, internal and on by default) now lives in `/quest/0.22.x/quic-adaptive-ack-frequency.md` (superseding the 2026-11-26 deferral of cwnd-scaled thresholds and public threshold knob; rejected: keeping the public threshold knob here). This quest owns local receiver `max_ack_delay` (default 50 ms), tail-room ACK piggybacking, exact `SendBuffer::fit` varint sizing, and `self.arrival` ACK delay.

Guidance:

- **Configurable local `max_ack_delay` past 25 ms**: Add `max_ack_delay` to `transport::Config` (default 50 ms, as decided). Keep `transport_parameters.rs`'s 25 ms constant as the RFC wire default, which decoding assumes for an omitted parameter and encoding omits; set the advertised value from config in `TransportParameters::new`, and initialize the local receiver ACK timer (`AckFrequencyState`) from config too, testing with `ACK_FREQUENCY` disabled and enabled (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707)). Keep the local receiver's initial RFC 9000 `ack_eliciting_threshold` at `1` (the peer's `ACK_FREQUENCY` frames still override it when negotiated).
- **Tail-room ACK piggybacking (`connection/mod.rs:4024-4067`, `spaces.rs:656-714`)**: Today `streams.write_frames` consumes up to `max_size` before `try_populate_acks`, leaving 0 bytes on full-MTU packets. When `pending_acks` has unacked packets and at least `max_ack_delay / 2` has elapsed since `earliest_ack_eliciting_since_last_ack_sent` (or whenever space naturally remains), write the ACK before filling the rest with `STREAM` frames, or force an explicit `STREAM` length when a frame follows, so the ACK rides on outgoing data instead of spawning a standalone ACK-only packet. Merely shrinking the `STREAM` budget does not work: `SendBuffer::fit` drops the length when data fills it, so the peer reads the appended ACK as stream payload; check that a full-MTU packet decodes to both frames (found re-reviewing [moq-dev/moq#9707](https://github.com/moq-dev/moq/pull/9707)). Keep immediate dedicated ACKs on loss/reordering, ECN CE (on an `ECT(1)` path, only a CE state change, as `quest/m4/quic-l4s-accecn.md` plans), `IMMEDIATE_ACK`, and `max_ack_delay` expiry.
- **Exact `SendBuffer::fit` length varint (`send_buffer.rs:36-50`)**: Subtract the exact `VarInt::size` (1–2 bytes for <= 16 KiB packets) rather than `8`, eliminating avoidable 1–6 byte trailing STREAM splits.
- **Accurate ACK delay (`connection/mod.rs:2594`)**: Pass `self.arrival.unwrap_or(now)` into `PendingAcks::insert_one` so event-loop scheduling lag isn't folded into peer RTT.
- **Verification**: Add sim tests measuring packet and ACK counts on bidirectional and unidirectional media streams (confirming fewer standalone ACKs and faster tail-loss recovery on bufferbloat links), plus an isolated lost tail at 25 ms and 50 ms, and verify compatibility with existing interop tests.

Public API: additive (new field(s) on `#[non_exhaustive] transport::Config`). Wire: none (standard RFC 9000 `max_ack_delay` transport parameter and `draft-ietf-quic-ack-frequency`).

## Waiting

- Maintainer: How should kuic validate the new local `max_ack_delay`? It advertises a 1 ms minimum, and RFC 9000 requires less than 16384 ms. No current public `ConfigError` variant describes this failure.
  - Add `ConfigError::MaxAckDelay` (Recommended) - reject out-of-range durations in `transport::Config::validate` and use the same whole milliseconds for the timer and wire.
  - Use a validated duration newtype - keep invalid values out of the field at the cost of another public type and constructor.

## Related

- [Adaptive ACK frequency for application-limited flows](/quest/0.22.x/quic-ack-frequency-app-limited.md) - extends the sender policy in [moq-dev/moq#11325](https://github.com/moq-dev/moq/pull/11325) to flows that stay in Startup
- [Per-stream deadlines and proactive TLP](/quest/m4/quic-deadline.md) - proactive TLP ahead of PTO for deadline-bearing streams
- [Packet, ACK, and syscall count tracking](/quest/m4/quic-packet-count-metrics.md) - guards packet and ACK ratios across sim and `moq-bench`
