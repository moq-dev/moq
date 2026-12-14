# [S] kuic's lazy ACK never displaces a full DATAGRAM

## Goal

A kuic sender of DATAGRAMs too large to share a packet with an ACK never sends a packet of only an ACK and a PING because its lazy ACK, the one `PendingAcks::maybe_ack_non_eliciting` queues after more than 10 non-ACK-eliciting packets, displaced the DATAGRAM. The PING makes the peer acknowledge a packet that carried nothing but that ACK.

## Plan

[moq-dev/moq#11565](https://github.com/moq-dev/moq/pull/11565) stopped its early (half-delay) ACK from going when the first frame scheduled behind it would not fit (`StreamsState::next_datagram` in `Conn::populate_packet`). The lazy ACK sets `immediate_ack_required`, so it goes at the front of the packet as a due ACK does, and a near-MTU DATAGRAM behind it waits for the next packet while `planned_frames_missing` adds a PING. Measured in `tests::ack_delay::ack_never_displaces_a_full_datagram` at the full 3 Mbit/s `RATE`: one or two such packets in 2 s (an ACK of a dozen of the server's ACK-only packets, ACK Delay 0).

Make the lazy ACK go as the early one does, only when the first scheduled frame still fits behind it, rather than marking it due: `maybe_ack_non_eliciting` returns whether one is owed and `populate_packet` takes it on the early ACK's path. Check that an ACK held back this way still goes once the peer's next ACK-eliciting packet makes one due, and run that test at the full `RATE` with `ack_ping == 0`.

## Related

- [ACK_FREQUENCY for app-limited flows](/quest/0.22.x/quic-ack-frequency-app-limited.md) - also reduces the ACKs a datagram receiver sends
