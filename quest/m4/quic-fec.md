# [M] Plan forward error correction for moq-quic on its own route

## Goal

A plan for forward error correction in moq-quic that the maintainer has
picked: its wire, what it covers, how it is negotiated, how it behaves with
multipath, and the quests that build it. Whatever it settles, a connection
that does not use it runs a copy of the connection with none of it compiled
in, as [the route seam](/quest/m3/quic-multipath/routes.md) gives every
extension.

This is the plan, not the build, and it does not design the code here. It
exists now because the route seam's rules were measured against FEC as the
second extension, and what that found has to reach whoever plans it.

## Plan

There is an experiment to start from: commit `dbd4d8d0d` on the branch
`experiment/quic-fec`, which is in the maintainer's checkout and not
pushed, with its own notes under "Forward error
correction (experimental)" in its `rs/moq-quic/README.md` and simulator
results for scattered loss and fades. It adds repair packets for stream
data to the one `Connection`, with an encoder and a decoder tested at run
time.

Measured 2026-11-30, planning the route seam (the planning PR's Evidence
has the commits and commands):

- **As written, it costs a connection that does not use it 1.0% to 1.9%**
  in Callgrind instructions on moq-quic's receive, send, and handshake
  rows. That is the cost [multipath](/quest/m3/quic-multipath/core.md) was
  held for, so it cannot land as run-time tests on the shared connection.
- **Behind a route, its own cost folds away.** Its thirteen touch points
  (the transmit loop, `populate_packet`, `can_send_1rtt`,
  `predict_1rtt_overhead`, `PacketBuilder::finish_and_track`, and per packet
  and per frame in the receive loop) needed one accessor pair and one
  explicit test; the per-frame bookkeeping it added to the receive loop
  disappeared without being restructured.
- **One hook object holding the extension costs what the run-time tests
  do** (1.1% to 2.4%), so a plugin interface is not a way around the seam.

What the seam needs from this plan, each found on the experiment:

- **Negotiation that settles the route at the handshake.** The experiment's
  one transport parameter is an offer to receive repairs. It does not say
  whether the peer will send any, so an endpoint that offered would stay on
  the FEC route for the connection's life even if no repair ever comes.
  Each direction needs to be known from the transport parameters: who
  sends, and who rebuilds.
- **A decision for FEC with multipath.** The experiment names the packets a
  repair covers by packet number in one number space, and reserves room in
  every packet from one overhead estimate. Multipath has a number space and
  an overhead per path, so the two together need code neither has alone.
  Until a consumer runs both, a connection that negotiates both runs the
  one route that holds every extension.
- **Its frame, transport parameter, and sent-packet flag live in shared
  code** (`frame.rs`, `transport_parameters.rs`, `SentFrames`), which every
  route compiles. Keep what it adds there to cold paths.

Open, for the planning interview rather than for this placeholder: the
wire (the experiment's private frames against
[draft-zheng-quic-fec-extension](https://datatracker.ietf.org/doc/draft-zheng-quic-fec-extension/)),
coverage per stream or per connection, how a rebuilt packet is
acknowledged, which congestion controllers it is offered with, and whether
streams with repairs beat datagrams carrying the same repairs, which the
experiment did not compare.

Public API and wire: none from this quest; the plan it produces says what
the build adds.

## Required

- [moq-quic compiles a connection once per route](/quest/m3/quic-multipath/routes.md) - the seam and the rules an extension follows

## Related

- [QUIC multipath](/quest/m3/quic-multipath/README.md) - the first extension on the seam, and the one FEC has to compose with
