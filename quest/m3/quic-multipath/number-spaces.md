# [M] kuic's packet-number spaces live on the path

## Goal

`spaces.rs` splits the encryption level's `PacketSpace` (keys, crypto and
pending frames) from the path's `NumberSpace` (packet numbers, ACKs, sent
packets), and each `Path<R>` holds its own `[NumberSpace; 3]` behind the
route's `Spaces` type. The previous keys remember the path of the received
packet that ended their phase. Only the one-path route is compiled, so
behavior, the wire, and the public API are unchanged, and
`size_of::<Conn<One>>()` stays within `one_path_layout`'s bound.

## Plan

One of three pieces that per-path state split into on 2026-12-06 (maintainer, on
[moq-dev/moq#10787](https://github.com/moq-dev/moq/pull/10787); the path route
landed first in [moq-dev/moq#10967](https://github.com/moq-dev/moq/pull/10967)). It can be built
and reviewed in parallel with
[connection IDs and ack frequency](https://github.com/moq-dev/moq/pull/11159);
whichever lands second rebases a few dozen lines (`overhead_1rtt` and its
callers, `datagram.rs`, and the ACK_FREQUENCY arm of `process_payload`).

Lift from PR 9897's head `540565525`, leaving out every `R::many` branch and
the abandoned-path ACK loops (the one in `populate_packet` reads an abandoned
path's spaces), and keep out the hot-path splits
[the protocol](/quest/m3/quic-multipath/core.md) dropped:

- `spaces.rs`: `PacketSpace` split from `NumberSpace`, the `NumberSpaces`
  trait over `[NumberSpace; 3]`,
  `PacketSpace::{overhead_1rtt, can_send, unacked_crypto}`,
  `NumberSpace::maybe_queue_probe`, and `PacketNumberFilter::{peek,
  allocate}` taking the `NumberSpace`. `Retransmits::retire_cids` goes with
  connection IDs; `Spaces`, `PathFrames`, `Retransmits::forget_path`,
  `NumberSpace::resend_in_flight`, and `PendingAcks::{follow,
  heard_since_sent}` stay with the protocol.
- `route.rs`: `Route::Spaces`, `[NumberSpace; 3]` on the one-path route.
- `paths.rs`: `Path::spaces`, `PathData::sent` taking the `NumberSpace`, and
  `spurious_loss` and `drain_lost` moved out of `connection/mod.rs`.
- `packet_crypto.rs`: `PrevCrypto<P>` and `decrypt_packet_body` taking the
  path and its number spaces. `phase_start` and `DecryptPacketResult::current`
  stay with the protocol, as do `Dedup::any` and the `received &&` check in
  `decrypt_packet_body` it feeds, which relaxes key-update validation for
  multipath and would change the one-path route's behavior.
- `packet_builder.rs` and `bandwidth_probe.rs`: read the number spaces from
  the path.
- `datagram.rs`: `PacketSpace::overhead_1rtt(cid_len, pn_len)`, since the
  packet space no longer holds the largest acked packet. Connection IDs
  rewrites the same line.
- `connection/mod.rs`: the `NumberSpace` uses (about 93) move from
  `self.spaces[s]` to the path's spaces, and the `PacketSpace` uses stay.

It changes no behavior, so verify it as the path route does: the whole kuic
suite and every drill mutation, `one_path_layout`, and no counted row more
than 1% over the merge-base (`just bench-kuic count`, per `rs/kuic/AGENTS.md`;
hardware counters run before release and in the planned nightly series, not per
PR).
Splitting one array into two moves the fields each packet touches, so read
the receive, send, and `endpoint_tls/one_rtt` rows; `packet_crypto.rs`
changes, so count the real-crypto rows. The outside review is a
behavior-equivalence review of key updates, packet-number spaces, and
duplicate detection.

## Hosts

- linux - acceptance counts instructions under Valgrind

## Related

- [An established idle QUIC connection drops what it no longer needs](/quest/m3/idle-conn-memory/quic-state.md) - boxes the Initial and Handshake spaces behind a `Spaces` type in `spaces.rs`, the file this splits into `PacketSpace` and `NumberSpace`; the second to land builds on the first's types
