# [S] kuic's ACK_FREQUENCY Reordering Threshold follows the adapted packet threshold

## Goal

When `ACK_FREQUENCY` is configured and a path raises its packet threshold
after a spurious loss, kuic sends a new `ACK_FREQUENCY` whose Reordering
Threshold matches the raised threshold, as draft-ietf-quic-ack-frequency-14
section 6.2 recommends, so the peer stops eliciting immediate ACKs for
reordering kuic already tolerates.

## Plan

From [#10154](https://github.com/moq-dev/moq/issues/10154), a loose end of
[moq-dev/moq#10090](https://github.com/moq-dev/moq/pull/10090), which raises
`path.reordering` to the reordering a path showed (`rs/kuic/src/connection/mod.rs`)
and documents that the requested `reordering_threshold`
(`rs/kuic/src/config/transport/ack_frequency.rs`) stays at its configured
value.

- The frame sends `config.reordering_threshold`; send the larger of it and
  `path.reordering` instead, and queue a fresh `ACK_FREQUENCY` whenever that
  effective threshold changes: when it rises, and when migration or a
  fallback moves the connection to a path whose threshold is lower, so the
  peer never keeps a stale high one. A configured `0` (never elicit an
  immediate ACK) stays `0`.
- Update the field's doc, and cover it beside
  `rs/kuic/src/tests/characterize/ack_frequency.rs`: a spurious loss on a
  reordering path raises the requested threshold, and the peer's immediate
  ACKs drop.
- Left as is in #10090's review: the raised threshold never decays (RFC 9002
  and quiche keep it too, and `MAX_REORDERING` caps it).

## Related

- [ACK packing and PTO](/quest/m3/quic-ack-packing-and-pto-duplication.md) - also changes the `ACK_FREQUENCY` request in `ack_frequency.rs`
