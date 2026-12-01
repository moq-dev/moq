# [L] A connection that negotiated multipath costs less on one path

## Goal

A kuic connection that negotiated multipath and runs on one path, which is
a bonded publisher between links, costs less beside a connection that did
not negotiate it than the first-pass budget
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897) landed with:
at most 8% more instructions per packet received or sent, and per
handshake 8% more at a path limit of 1 and 35% more at 4. This pass brings
it to the figure picked below, which replaces the first one in
[the epic](/quest/m3/quic-multipath/README.md) and `rs/kuic/README.md`,
held by the same counted rows.

A connection that did not negotiate multipath stays within the epic's 1%
bound, and what several paths cost per packet is
[striping's](/quest/m3/quic-multipath/stripe.md).

## Plan

Decided 2026-12-01 (maintainer, on
[moq-dev/moq#9897](https://github.com/moq-dev/moq/pull/9897#issuecomment-7310555806)):
✅ 8% per packet and 8% per handshake at a path limit of 1, 35% at 4, as a
first-pass budget held by the `*_negotiated` counted rows (rejected: 4% per
packet now); later optimization passes drive the many-path cost down. This
is the first of them.

Where the cost sat as PR 9897 landed, by function, each negotiated row
against its one-path row in the same Callgrind run of symbolized bench
binaries at `835737985`:

- `receive_lease_negotiated::paths_1/read/streams_16[packets_16]`, +4.1%
  (+5.4M of 130M instructions): the many-path `populate_packet` +1.57M,
  49% over its one-path copy; `handle_event` inside the forwards' cold
  trampoline, +1.83M against 1.25M inline on the one-path route;
  `transmit_on` +0.66M; `on_packet_authenticated` +0.37M; `handle_decode`
  +0.36M; `ManyPath::take_sent` +0.27M, the map of multipath frames per
  packet in flight that every acknowledged packet consults;
  `set_loss_detection_timer` +0.27M; and `reset_path_idle` +0.18M, which
  computes the path's PTO for every packet received.
  `send_write_negotiated` (+4.5%) splits the same way.
- `endpoint_handshake_negotiated::paths_1`, +6.5% (22K instructions a
  handshake): `memcpy` is +0.79M of the +1.42M, promotion moving the
  one-path connection into the boxed many-path one, then the forwards'
  trampolines and `promote`.
- `endpoint_handshake_negotiated::paths_4`, +31%: the extra connection IDs'
  reset tokens are +3.1M of the +6.8M in SHA-256's block function, since
  the reset key's HMAC hashes its padded key again for every token
  (`crypto/provider.rs`), then `memcpy` +0.98M and the extra connection
  IDs' allocations and hash map growth.
- The budget's tightest row is
  `receive_lease_negotiated::paths_4/read/streams_1[packets_2]`: +7.40%
  in the counted series as PR 9897 landed, and +8.10% in a symbolized
  build of an earlier head.

Recommended, open to review:

- Build the many-path connection in its box, so promotion copies each
  field once.
- Keep a sent packet's multipath frames with it only when it carries any,
  so acknowledging one without them, nearly every packet, skips the map.
- Keep the HMAC's inner and outer key states once per reset key, so a
  token costs two SHA-256 blocks instead of four. This halves what every
  connection's handshake spends on reset tokens, so count it against the
  one-path rows too.
- Derive a path's idle deadline from when it last heard where the timers
  are read, instead of computing its PTO for every packet.
- Count what the many-path `handle_event` spends inside the cold
  trampoline before changing the forwards: the trampoline keeps the
  one-path forwards small, which the 1% bound needs.

## Hosts

- linux - counts instructions under Valgrind

## Waiting

- Maintainer: What should this pass bring a negotiated connection on one path down to? PR 9897 landed a first-pass budget against a one-path connection at the same commit, 8% more instructions per packet and per handshake 8% more at a path limit of 1 and 35% more at 4, and measured +4.3% to +7.4% per packet, +6.5% per handshake at limit 1, and +31% at 4. The Plan names where that goes.
  - 4% per packet; per handshake 4% at limit 1 and 20% at 4 (Recommended) - half the first budget: promotion's copies and the reset tokens' HMACs are most of the handshake's cost, and the packet assembly, the sent-frame map, and the idle deadline most of the per-packet cost, each with a fix named above
  - 2% per packet; per handshake 2% at limit 1 and 10% at 4 - close to a connection that did not negotiate, likely needing the many-path packet assembly restructured rather than trimmed
  - No figure up front - the pass cuts what the attribution names and proposes the budget it reaches, as PR 9897 did

## Required

- [Striping](/quest/m3/quic-multipath/stripe.md) - rewrites how the many-path route picks a path for each packet, in the packet assembly where most of the per-packet cost sits, so tuning it first would be redone

## Related

- [A one-path connection's hot code sits together again](/quest/m3/quic-multipath/layout.md) - the one-path route's cycles; a layout can also place the many-path route's code apart
