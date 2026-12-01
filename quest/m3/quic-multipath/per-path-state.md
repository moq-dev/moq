# [XL] kuic's one-path route keeps its state per path

## Goal

`Conn<R>` holds its per-path state behind the route type (packet-number
spaces, path timers, connection IDs, counters, ack frequency, bandwidth
probes, and the previous keys), and the send, receive, timer, and loss
paths take the path they act on. Only the one-path route is compiled, so
behavior, the wire, and the public API are unchanged, and
`size_of::<Conn<One>>()` stays within `one_path_layout`'s bound.

## Plan

Split out of [moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897)
(see [the epic](/quest/m3/quic-multipath/README.md)). It takes the
mechanical change from `self.path` to a path parameter out of the protocol
PR, so that PR's `connection/mod.rs` keeps only the multipath hooks, about
400 lines instead of about 3,000. Lift from its head `540565525`, leaving
out every `R::many` branch, `Promote`, `drop_stale_frames`, and the
abandoned-path ACK loops:

- `spaces.rs`: `PacketSpace` split from `NumberSpace`, the `NumberSpaces`
  trait over `[NumberSpace; 3]`, and `Retransmits::retire_cids` keyed by
  path. `Spaces`, `PathFrames`, and `Retransmits::forget_path` stay with
  the protocol.
- `timer.rs`: `PathTimer` and its table split out of `Timer`.
- `paths.rs`: `Path<R>`, the `PathState` trait with its `()` impl, and the
  per-path methods moved out of `connection/mod.rs`. `PathMap` stays with
  the protocol.
- `cid_state.rs`: `Cids { local, remote }`, here rather than in
  `multipath.rs`, since both routes use it.
- `route.rs`: `Route` and `Paths<P, T>` grown to what the one-path route
  needs, with `Route::local` returning `Option<IpAddr>` until the protocol
  widens it.
- `ack_frequency.rs`, `bandwidth_probe.rs`, `datagrams.rs`,
  `packet_builder.rs`, `packet_crypto.rs` (`PrevCrypto<P>`, without
  `phase_start`), and `stats.rs` (`Counters`) taking the path.
- `connection/mod.rs`: the per-path fields replaced and the path threaded
  through, with `received_path_response`, `received_new_cid`, and
  `received_retire_cid` as methods.
- The two drill mutations in `test/drill/mutations/` retargeted, so both
  still trip.

Defer anything the one-path route never calls (`PendingAcks::follow`,
`heard_since_sent`, `NumberSpace::resend_in_flight`) to the protocol rather
than land dead code.

It changes no behavior, so verify that three ways: the whole kuic suite
and both drill mutations pass unchanged, `one_path_layout` holds, and no
counted row is more than 1% over the merge-base, with the hardware counters
read against A/A copies of each side. The outside review is a
behavior-equivalence review: anti-amplification, ECN, migration and
fallback, and the order timers fire in.

## Required

- [The frame codecs](/quest/m3/quic-multipath/frames.md) - `path::Id`
- [Per-path packet protection](/quest/m3/quic-multipath/packet-keys.md) - the packet builder seals with a path
- [The endpoint's per-path maps](/quest/m3/quic-multipath/endpoint-paths.md) - events carry a path
- [The hot-path splits](/quest/m3/quic-multipath/hot-path.md) - the splits this keeps intact

## Related

- [Demote stale sessions' routes](https://github.com/moq-dev/moq/pull/9838) - edits kuic's keep-alive in `connection/mod.rs`; whichever lands second rebases over it
