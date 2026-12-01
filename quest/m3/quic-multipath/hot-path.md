# [M] kuic's per-packet helpers split their rare cases out of line

## Goal

kuic's send and receive paths keep their common case inline and move rare
cases into cold out-of-line functions, `ResetToken::new` signs on the stack
instead of allocating, and a client discards its Initial keys on
HANDSHAKE_DONE if they are still held. The counted rows get faster against
the merge-base, and no row of a bench that runs no connection code moves.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)). ✅ It lands ahead of
the protocol, so the protocol's 1% check measures what the many-path route
really costs the one-path route instead of hiding it behind these savings
(decided 2026-12-01, rejected: keeping them in PR 9897).

Lift from its head `540565525`:

- Its commit `fe04274a6d` (P1): inline guards with out-of-line bodies in
  `qlog.rs`, `PathResponses`, `PathData::sent`, `AckFrequencyState::on_acked`,
  `PacketNumberFilter::allocate`, and `observe_credit`, `#[inline]` on
  `can_send`, `packet_received`, `unprotect_header`, and
  `MtuDiscovery::on_acked`, and `pto_count` as `u16`.
- Its commit `0f4008eb94` (P3): `write_control_frames` and
  `write_frames_into` with out-of-line bodies, and `populate_packet`
  `#[inline(never)]`.
- `ResetToken::new` signing into a `MAX_HMAC_LEN` stack buffer
  (`crypto.rs`, `token.rs`), refusing a key whose signature is longer.
- In `Frame::HandshakeDone`, discarding the Initial space if it is still
  held. RFC 9001 discards Initial keys when the client first sends a
  Handshake packet; a server that sends HANDSHAKE_DONE first otherwise
  leaves them for the connection's life, which PR 9897's outside review
  found becomes a remote panic once other paths exist. Test it on one path:
  HANDSHAKE_DONE before the client's Handshake flight drops the Initial
  keys.

Each attribute says in a comment which counted row needs it. Report every
counted row against the merge-base, and the hardware counters with A/A
copies of each side, as the epic's measurement section says. PR 9897
measured 2% to 3% on `receive_lease_counted` and `send_write_counted`.

## Related

- [Per-path state on the one-path route](/quest/m3/quic-multipath/per-path-state.md) - builds on these splits
