# [M] SRT on the shared socket

## Goal

`moq-srt` serves from the demuxed UDP socket beside QUIC, so an SRT encoder
dials the relay's one port and the flow table pins its 4-tuple after the
induction handshake. An SRT ingest whose peer goes silent aborts its
broadcast instead of finishing it as if the peer had shut down.

## Plan

The fork is kodecs's `kodecs-srt` (decided 2026-11-30): its sans-io state
machines live there, while the driver that feeds them stays in `moq-srt` and
moves onto the demuxed socket here. A close cause recorded in the state
machine lands in `kodecs-srt` first.

Decided 2026-11-28 (maintainer, `/quest-import` of
[moq-dev/moq#9776](https://github.com/moq-dev/moq/issues/9776)): ✅ the driver
runs `kodecs-srt`, kodecs's [fork](/quest/m3/srt-fork.md) of srt-rs, not upstream
`srt-protocol` (rejected: depending on an unmaintained library). The fork
already drops `srt-tokio`, so this quest moves its driver onto the demuxed
socket. Record the close cause in the fork's state machine where it's known,
rather than inferring it from packets in the driver. The history below is
from before the fork.

`srt-tokio` 0.4 takes a `tokio::net::UdpSocket` in `bind_with_socket` and
nothing more abstract. Decided 2026-09-30: `srt-protocol` is sans-io, so
`moq-srt` drives its `Listen` and `Connection` state machines directly on the
demuxed packets. That is more code, but it removes the dependency on
`srt-tokio`'s socket handling. An upstream socket trait was rejected:
upstream (now rosalyntg/srt-rs) has not been pushed since 2024-05, and its
maintainer said they do not actively support it.

The demux side extends `kuic_sock::demux`, whose `Flows` table today pins a
remote to WebRTC only, and the tokio listener's `quic::demux::Demux`, which
diverts inline in the QUIC socket's receive: add an SRT class with its own
feed and bounded `Queue`, and an owner per pin. A 4-tuple already pinned to
WebRTC (ICE succeeded) is never tested for SRT.
An unknown 4-tuple whose full SRT handshake header matches (control bit,
type 0, and the SRT magic, not merely `80 00`) pins to SRT provisionally:
the provisional table is small and bounded, per-source rate limited, and an
entry lives only a few seconds unless the SRT stack reports the conclusion
handshake complete, at which point it is promoted and routes there until
the SRT peer idle timeout. A spoofed flood therefore fills a fixed table
for seconds, not the idle timeout. Add the induction-packet check with a
test vector from a real encoder, a vector that an RTP PT0 packet is not
induction, and a test that floods provisional entries without evicting an
established one.

The driver also tells a clean end from a failure, in both the server and
the `Client` pull (`serve_publish`): a close without a valid peer Shutdown
control packet aborts the broadcast, and a clean shutdown finishes it.
Decided 2026-10-24 to land it here rather than in m1: srt-tokio 0.4.4 ends
its stream with `None` for a peer Shutdown, the peer idle timeout, and a
socket error alike, and srt-protocol keeps no close cause, so only a driver
that sees every inbound packet can tell. Test both with a mocked clock,
which the driver allows by taking `now` as input; srt-tokio reads std's
clock, so `tokio::time::pause` cannot drive its idle timeout.

Noted 2026-10-31 from [moq-dev/moq#7095](https://github.com/moq-dev/moq/pull/7095):
a pinned lookup in the demux's flow table hashes with SipHash, about 20 ns.
Once SRT pins send every SRT datagram through that path, measure a faster
keyed hasher with the `demux_route` bench and switch if it pays.

Tests: `moq-srt`'s existing integration test runs against the shared socket
with a QUIC client active on the same port; a QUIC short header from a new
4-tuple during an SRT session still reaches QUIC.

## Required

- [SRT fork](/quest/m3/srt-fork.md) - the owned sans-io stack and driver this moves onto the shared socket
