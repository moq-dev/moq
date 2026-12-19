# One port

## Goal

A relay, or a binary embedding the gateway crates beside one, speaks
everything it serves on one UDP port and one TCP port. UDP carries QUIC
(WebTransport and raw moq), the WebRTC media path (STUN, DTLS, SRTP) for
WHIP and WHEP, and SRT. TCP carries TLS-terminated
HTTP (WebSocket qmux, WHIP and WHEP signaling, HLS, ops), `tls://` qmux,
RTMP, and RTMPS.
Upstream delivers the demux and stacks that accept a fed socket or stream;
`moq-relay` itself serves QUIC and HTTP on them,
and an embedder such as moq.pro's edge wires WebRTC, RTMP, and SRT, which the
relay binary has never spoken. An operator opens 443 twice and is done; a client on
a network that permits only 443 reaches every protocol.

The demux is a `kuic-sock` primitive over the tokio backends.
[`moq-uring`'s workers](/quest/m3/uring-demux.md) host it later; that is not
a blocker for this line.

## Plan

Deferred to m2 in the 2026-09-30 audit: the consumer is moq.pro's edge. SRT
originally landed in [moq-dev/moq#12269](https://github.com/moq-dev/moq/pull/12269),
is reverted for `0.22.0` in [revert-one-port-srt-demux](/quest/0.22.0/revert-one-port-srt-demux.md)
because it left `kuic-sock` and `moq-srt` half-wired, and re-lands cleanly in
[srt-demux](/quest/0.22.x/one-port/srt-demux.md):
`moq_tokio::quic::demux::Demux::srt` (or `moq_relay::Relay::srt`) feeds
`moq_srt::Server::feed`, which drives `kodecs-srt`, kodecs's sans-io
[fork](https://github.com/moq-dev/kodecs/tree/main/kodecs-srt) of srt-rs.

Decided 2026-10-05, from moq.pro's audit: `moq-webrtc` taking a fed socket
([rtc-feed](/quest/0.22.x/one-port/rtc-feed.md)) joins this line, and
[the io_uring demux](/quest/m3/uring-demux.md) is planned beside it, all in
m2 rather than m3, since moq.pro's edge cutover and its uring rollout wait on
them.

The UDP demux has landed: `kuic_sock::demux` classifies, and the tokio QUIC
listener's socket diverts the WebRTC media path inline in its receive to a
`moq_tokio::quic::demux::WebRtc` feed, which `moq_relay::Relay::webrtc`
hands an embedder. QUIC shard steering landed in #5638; reuse its filter rather than
recreating that completed work.

Decided 2026-10-31 by the maintainer, in
[moq-dev/moq#7095](https://github.com/moq-dev/moq/pull/7095): the split runs
inline in the QUIC socket's `poll_recv`, not in a task owning the socket and
fanning out to per-stack virtual sockets, so a QUIC datagram keeps its
zero-copy, same-task path and its GRO batch. The API stays as shipped:
`moq_tokio::quic::demux::Demux` in `server::Config::demux`, `Demux::webrtc()`
returning the `WebRtc` feed, and `moq_relay::Relay::webrtc()`. SRT adds its
class to the same inline split, with `Demux::srt()` and `Relay::srt()` beside them.

### Classifying a datagram

RFC 7983 already partitions the first byte: STUN is 0 to 3, DTLS 20 to 63,
RTP and RTCP 128 to 191. QUIC fills the gaps: a long header is 192 to 255 and
a short header 64 to 127, as long as the fixed bit is set, so the QUIC
config disables QUIC-bit greasing (RFC 9287) explicitly. `kuic` turns it
on by default, but the existing shard-steering path already disables it in
`rs/moq-tokio/src/quic/backend.rs`. The shared demux must apply the same
requirement to every QUIC endpoint it serves, including an unsharded one.
SRT does not fit:
its data packets start with a 0 bit and its control packets with a 1, so both
overlap. SRT is demuxed by flow instead. A 4-tuple ICE has succeeded on is pinned
to WebRTC in the outer table before any SRT test, because an RTP v2 packet
with marker 0 and payload type 0 begins `80 00`, the same two bytes as a
naive SRT induction check. An SRT caller's handshake request is classified
only for unpinned tuples, by its full header (control type 0, no destination
socket, and an HSv4 induction or HSv5 conclusion; only the listener's answer
carries the SRT magic), not the first two bytes. The classification keeps no
state, so a spoofed flood has no table to fill; the SRT listener pins a tuple
once its handshake completes, before answering, and every later packet from it
follows that pin regardless of byte until the connection ends. Anything else
from an unknown 4-tuple with a QUIC-shaped first byte is QUIC, which
handles its own migration by connection id. An RTP-shaped packet from an
unknown tuple is not SRT; it is dropped or given to the WebRTC mux.

### Virtual sockets

One OS socket, or one shard of a reuseport group, is read by the QUIC
endpoint's own socket, which keeps QUIC in place and copies every other
class into that stack's bounded feed, shared by every shard. Sends go
straight to the shared socket, so every stack answers from the same address
and port. `moq-webrtc`'s `Mux` already demuxes STUN by ufrag
internally and takes a fed socket in
[WebRTC on the shared socket](/quest/0.22.x/one-port/rtc-feed.md). `moq-srt`
feeds the SRT share's datagrams to `kodecs-srt`'s sans-io state machines.

### STUN

A Binding request carrying USERNAME is an ICE check and goes to WebRTC, as
does every Binding response, since the WebRTC agent runs full ICE and only it
sends requests from this port. Any other STUN is dropped and counted: the
shared port never answers public Binding requests. Decided 2026-11-14
(maintainer): the relay serves no public STUN responder, since peer-to-peer
routing, its only consumer, left the repository.

## Related

- [One port on the io_uring workers](/quest/m3/uring-demux.md) - the io_uring workers host the UDP demux
- [Stream transports](/quest/m4/stream-transports/README.md) - the io_uring workers that would host the TCP acceptor later
