# [L] One port on the io_uring workers

## Goal

`moq-uring`'s workers host the one-port demux, so a relay on the ring serves
everything the tokio backend does on its one UDP port: QUIC on the worker,
and WebRTC media and SRT reaching their tokio stacks from the same socket.

## Plan

Decided 2026-10-05: the uring workers host the demux. Rejected: keeping
non-QUIC traffic on a separate tokio socket or port on uring nodes, which
reverses the [one-port line](/quest/0.22.x/one-port/README.md)'s point.

Decided 2026-10-05: it ranks in m2 below the bitrate caps, not right after
one-port. The uring rollout is a performance change and the caps are a
customer feature, and moq.pro already ranks one-port above its uring
rollout.

Decided 2026-10-08: the UDP demux shrinks to QUIC plus the WebRTC hook, and
the relay serves no public STUN responder, so the ring carries no STUN
responder class either. An ICE Binding request is WebRTC traffic and
follows that class.

Each worker's endpoint receives a batch and feeds every segment straight to
the QUIC endpoint. The classifier, pin table, per-source `Queue`, and
`Counters` in `kuic_sock::demux` run first on each segment, as the tokio
listener's socket does inline in its receive; only QUIC continues into the
endpoint. Until this lands, `moq_relay::Relay::webrtc` refuses an io_uring
relay. The worker is thread-per-core and `!Send`, while the consumers
of the other classes (`moq-webrtc`, `moq-srt`) run on
tokio, so non-QUIC datagrams cross to them on a `Send` channel, and their
replies come back through a remote-send path into the owning worker's ring,
which a fed `moq-webrtc` sends through. `moq_webrtc::Server::feed` takes the
tokio demux's `moq_tokio::quic::demux::WebRtc` today; its mux reads and sends
through crate-private `Feed` and `ice::Transmit` traits, so the ring's feed
implements those and gets its own constructor or joins that type. A flow
pinned on one shard keeps landing there because reuseport steers only QUIC by
connection ID.

Keep the cross-thread hop off the QUIC path: a QUIC datagram never leaves its
worker. Bound the channel per class with a drop counter, as the tokio demux
does.

Decided in the quest audit: functional parity requires the RTC and SRT feed
implementations, not only packet classification. Reuse their integration
tests through the uring remote-send path with a QUIC session active on the
same port, proving real WebRTC and SRT traffic reaches each stack and its
replies return through the owning worker. An echoed packet can test the
channel but does not prove stack integration. QUIC-bit greasing is already
off on the ring, from shard steering.

## Required

- [Serve SRT on the shared QUIC demux and abort silent SRT peers](/quest/0.22.x/one-port/srt-demux.md) - the SRT state machines fed through the shared demux

## Related

- [Stream transports](/quest/0.24/stream-transports/README.md) - the TCP half of moving the relay onto the ring
