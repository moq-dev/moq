# [S] Route all TCP and UDP listeners through kuic_sock::bind for Windows dual-stack parity

## Goal

Eliminate raw `TcpListener::bind`, `UdpSocket::bind`, and hand-rolled `socket2` listener binds across `moq-tokio`, `moq-srt`, `moq-rtmp`, `moq-webrtc`, and `moq-cli` by routing every production listener through `kuic_sock::bind::{tcp,udp}`, so `[::]` binds accept IPv4 traffic on Windows, avoid macOS ephemeral port collisions, enable TCP keepalive, and never hard-fail on IPv6-only/OpenBSD kernels.

Non-goals: modifying test-only `127.0.0.1:0` binds inside `#[cfg(test)]` modules, changing Unix domain socket binds, or changing `kuic_sock::bind`'s single-stack fallback behavior (tracked in [ipv4-only-and-ipv6-only-bind-fallback](/quest/0.22.0/ipv4-only-and-ipv6-only-bind-fallback.md)).

## Plan

Verified state on `main` (7 production bypasses of `kuic_sock::bind`):
1. `rs/moq-tokio/src/tcp.rs:380`: `tcp::Listener::bind` calls `tokio::net::TcpListener::bind(addr)` directly -> `--listen-tcp-bind [::]:...` leaves `IPV6_V6ONLY=1` on Windows and drops TCP keepalive and macOS ephemeral collision avoidance.
2. `rs/moq-tokio/src/websocket.rs:826`: standalone `websocket::Listener::bind` calls `tokio::net::TcpListener::bind(addr)` directly -> same Windows `IPV6_V6ONLY=1` break and missing keepalive.
3. `rs/moq-tokio/src/quic/backend.rs:1399`: `Forwarding::start` (QUIC-LB forwarding, which refuses unspecified binds) calls `std::net::UdpSocket::bind(config.bind)` directly -> bypasses 8 MiB UDP buffer sizing and macOS ephemeral collision avoidance (gaining those defaults rather than `[::]` dual-stack IPv4 reception).
4. `rs/moq-srt/src/srt/udp.rs:50`: `Network::bind` calls `tokio::net::UdpSocket::bind(addr)` directly -> binding SRT on `[::]:9000` silently drops all IPv4 SRT callers on Windows.
5. `rs/moq-rtmp/src/server.rs:306`: `moq_rtmp::Server::bind` calls `tokio::net::TcpListener::bind(addr)` directly -> binding RTMP on `[::]:1935` silently drops all IPv4 RTMP publishers/players on Windows.
6. `rs/moq-cli/src/auth.rs:891`: `moq auth serve` calls `tokio::net::TcpListener::bind(addr)` directly -> `--listen [::]:4440` silently drops IPv4 relay admission requests on Windows (unlike `moq-cli`'s web/WebRTC listeners, which already use `moq_tokio::bind::tcp`).
7. `rs/moq-webrtc/src/server/mux.rs:709-715`: `Mux::bind` hand-rolls `socket2` with `socket.set_only_v6(false)?` -> hard-fails on OpenBSD/v6-only kernels instead of best-effort, skips 8 MiB UDP buffer growth and macOS ephemeral collision avoidance, and skips Windows `SIO_UDP_CONNRESET`/`SIO_UDP_NETRESET` suppression (`ignore_icmp_unreachable` is currently called only for clients at `rs/moq-webrtc/src/session.rs:1061`).

Implementation:
- Replace the 4 TCP listener binds (`rs/moq-tokio/src/tcp.rs:380`, `rs/moq-tokio/src/websocket.rs:826`, `rs/moq-rtmp/src/server.rs:306`, `rs/moq-cli/src/auth.rs:891`) with `kuic_sock::bind::tcp(addr)` (or `moq_tokio::bind::tcp(addr)` in `moq-tokio`/`moq-cli`) adopted via `tokio::net::TcpListener::from_std`. Add `kuic-sock = { workspace = true }` to `rs/moq-rtmp/Cargo.toml` and `rs/moq-srt/Cargo.toml`.
- Replace `rs/moq-tokio/src/quic/backend.rs:1399` and `rs/moq-srt/src/srt/udp.rs:50` (for listener binds; keep caller binds family-matched to `remote`) with `kuic_sock::bind::udp(kuic_sock::bind::Udp::new(addr))` (calling `set_nonblocking(true)` before `tokio::net::UdpSocket::from_std` for SRT).
- Replace `rs/moq-webrtc/src/server/mux.rs:709-715` with `kuic_sock::bind::udp(kuic_sock::bind::Udp::new(udp_bind))`, apply `set_nonblocking(true)` + `tokio::net::UdpSocket::from_std`, and apply Windows `SIO_UDP_CONNRESET`/`SIO_UDP_NETRESET` suppression on the server mux socket too (sharing `ignore_icmp_unreachable` with `session.rs` or moving it into `kuic-sock` on Windows).
- Add regression tests verifying a `[::]:0` listener accepts an IPv4 `127.0.0.1` peer across `moq-tokio` (`tcp::Listener`, `websocket::Listener`), `moq-srt`, `moq-rtmp`, and `moq-webrtc` (`Mux::bind`).
- Run `just rs check` and the affected test suites on Linux and Windows.

Public API: none. Wire: none.

## Hosts

- windows - verify `[::]:0` listeners accept `127.0.0.1` peers and `moq-webrtc` `Mux::bind` suppresses `SIO_UDP_CONNRESET`/`SIO_UDP_NETRESET`

## Related

- [Support IPv4-only, IPv6-only, and Apple NAT64 hosts in client binds and DNS resolution](/quest/0.22.0/ipv4-only-and-ipv6-only-bind-fallback.md) - improves `kuic_sock::bind::bind_socket` off Apple platforms
- [Harden Windows UDP offloads, DF fallback, and malformed-packet handling in kuic-sock](/quest/0.22.0/kuic-sock-windows-udp-hardening.md) - companion Windows UDP fixes
