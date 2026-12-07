# [S] Reply from the reached local IP on multi-homed wildcard moq-webrtc binds

## Goal

On multi-homed hosts with wildcard UDP binds (`0.0.0.0` or `[::]`), `moq-webrtc` (`Server::bind`, and `Server::feed` once [WebRTC on the shared socket](/quest/m3/one-port/rtc-feed.md) re-lands it) captures each inbound datagram's destination local IP (`IP_PKTINFO` / `IPV6_RECVPKTINFO`) and replies from that same local IP so ICE checks and DTLS/RTP packets pass 4-tuple matching.

Non-goals: changing public `moq-webrtc` APIs or wire protocols.

## Plan

Tracked in [moq-dev/moq#10324](https://github.com/moq-dev/moq/issues/10324).

Today `Mux::bind` / `demux` (`rs/moq-webrtc/src/server/mux.rs`) reads with `UdpSocket::recv_from` without packet info, `Agent::next` (`rs/moq-webrtc/src/ice/agent.rs`) sends via `UdpSocket::send_to` leaving source IP selection to the kernel, and `Server::feed` ([moq-dev/moq#10317](https://github.com/moq-dev/moq/pull/10317), reverted until the API phase) left `Transmit.src_ip: None`. The bound path can be fixed now; thread `src_ip` through the feed when it re-lands.

Steps:
- Reuse `kuic-sock` packet-info support (or socket ancillary control messages) in `rs/moq-webrtc/src/server/mux.rs` to record the inbound local IP per datagram and thread it through ICE/DTLS/RTP replies in `rs/moq-webrtc/src/ice/agent.rs`, and through `Server::feed` (`Transmit.src_ip`) once it re-lands.
- Add a regression test on dual-address loopback (`127.0.0.1` and `127.0.0.2`, or IPv6 equivalents) bound on wildcard confirming replies use the local address the peer sent to.

Public API: none. Wire: none.

## Related

- [Serve WHIP and WHEP on a QUIC listener's shared port](/quest/m3/one-port/rtc-feed.md) - `Server::feed` path (`Transmit.src_ip`)

## Closes

- [#10324](https://github.com/moq-dev/moq/issues/10324)
