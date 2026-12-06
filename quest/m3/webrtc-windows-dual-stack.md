# [XS] Enable dual-stack IPv4 acceptance on Windows [::] binds in moq-webrtc

## Goal

Configure `moq-webrtc`'s `Mux::bind` (`rs/moq-webrtc/src/server/mux.rs`) to clear `IPV6_V6ONLY` on unspecified IPv6 binds (`[::]`) so dual-stack gateways accept IPv4 peers on Windows as they do on Linux, fixing `server::mux::tests::dual_stack_mux_routes_an_ipv4_peer_with_a_canonical_source` on Windows.

## Plan

- Build the UDP socket with `socket2` in `Mux::bind`, call `set_only_v6(false)` when binding an unspecified IPv6 address, set non-blocking, and hand it to Tokio's `UdpSocket::from_std`.
- Verify `just rs test -p moq-webrtc` passes on Windows and Linux.

## Closes

- [#10694](https://github.com/moq-dev/moq/issues/10694)
