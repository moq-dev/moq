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
- Every drill mutation in `test/drill/mutations/` that patches a file this
  rewrites (on `main`: the amplification, unpadded client Initial,
  congestion-window, and coalesced-CID ones) retargeted, so each still
  applies and still trips.

Defer PR 9897's helpers the one-path route never calls
(`PendingAcks::follow`, the `PendingAcks::heard_since_sent()` method,
`NumberSpace::resend_in_flight`) to the protocol rather than land dead code.
The connection's own `heard_since_sent` field on `main` drives keep-alive
and stays.

Also win back the per-frame cost the frame codecs left on the receive path,
since this rewrites `process_payload` anyway. Once `Frame` gained
`PathAck`, whose `Bytes` needs dropping, LLVM stopped inlining `Frame`'s
drop glue into `process_payload`. Each received frame that moves nothing
out (RESET_STREAM, MAX_DATA, PING, ...) now calls it, about 32
instructions a frame: +0.6% to +0.8% on `receive_reset` and `receive_stop`
([moq-dev/moq#10451](https://github.com/moq-dev/moq/pull/10451); the
maintainer accepted it there on 2026-12-03 and moved the fix here). One
route its outside review proposed: box `Ack::timestamps`, which allocates
only for receive timestamps, so `Ack` carries the path and PATH_ACK shares
the ACK variant. Confirm with callgrind that `process_payload` no longer
calls `drop_glue::<Frame>`.

It changes no behavior, so verify that three ways: the whole kuic suite
passes unchanged and every drill mutation still trips, `one_path_layout` holds, and no
counted row is more than 1% over the merge-base, with the hardware counters
read against A/A copies of each side. The outside review is a
behavior-equivalence review: anti-amplification, ECN, migration and
fallback, and the order timers fire in.

## Hosts

- linux - acceptance counts instructions under Valgrind and reads hardware counters through `perf_event_open`

## Required

- [Per-path packet protection](/quest/m3/quic-multipath/packet-keys.md) - the packet builder seals with a path
- [The endpoint's per-path maps](/quest/m3/quic-multipath/endpoint-paths.md) - events carry a path
- [The hot-path splits](/quest/m3/quic-multipath/hot-path.md) - the splits this keeps intact

## Related

- [Demote stale sessions' routes](https://github.com/moq-dev/moq/pull/9838) - edits kuic's keep-alive in `connection/mod.rs`; whichever lands second rebases over it
- [Fix dual-stack NAT rebinding, prev_path rollback, and probe gating](https://github.com/moq-dev/moq/pull/9712) - edits the same path code; whichever lands second rebases over it
- [An established idle QUIC connection drops what it no longer needs](/quest/m3/idle-conn-memory/quic-state.md) - boxes the Initial and Handshake spaces behind a `Spaces` type in `spaces.rs`, the file this splits into `PacketSpace` and `NumberSpace`; the second to land builds on the first's types
