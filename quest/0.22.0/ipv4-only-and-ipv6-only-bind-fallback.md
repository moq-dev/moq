# [M] Support IPv4-only, IPv6-only, and Apple NAT64 hosts in client binds and DNS resolution

## Goal

Ensure default MoQ, QUIC, and WebRTC client binds and hostname/literal resolution work reliably across single-stack IPv4-only hosts (`ipv6.disable=1` containers/VMs), IPv4-disabled sandboxes/kernels, and Apple iOS/macOS IPv6-only NAT64/DNS64 networks (RFC 7050), while avoiding unnecessary IPv4 probe sockets on non-Apple platforms.

Non-goals: changing explicit user-specified `--connect-bind` addresses (an explicit IPv6 bind on an IPv4-only host should still error clearly), rewriting RFC 8305 Happy Eyeballs staggering in `rs/moq-tokio/src/failover.rs`, NAT64 synthesis for `http://` IPv4-literal dev fingerprint fetches (`fetch_fingerprint` via `reqwest`; production dials use `https://` hostnames), or adding manual STUN/TURN relay servers to `moq-webrtc`.

## Plan

Verified state on `main`:
- **Default QUIC client bind fails on IPv4-only hosts (`rs/moq-tokio/src/connect.rs:159`, `rs/moq-tokio/src/quic/backend.rs:429,456-458,481-492`)**: `connect::Config` defaults `bind` to `"[::]:0"` and `Bind::open()` calls `kuic_sock::bind::udp("[::]:0")` directly with no fallback to `0.0.0.0:0`. On Linux hosts/containers booted with `ipv6.disable=1` (or environments returning `EAFNOSUPPORT`/`EADDRNOTAVAIL`/`EPROTONOSUPPORT`), every default Rust, `moq-cli`, `moq-ffi`, and `libmoq` client fails at startup before dialing.
- **Unconditional macOS IPv4 probe runs on all OSes (`rs/kuic-sock/src/bind.rs:131-159`)**: `bind_socket()` opens and binds an extra `AF_INET` probe socket (`Socket::new(Domain::IPV4, ...)?` + `probe.bind(0.0.0.0:0)?`) on every OS whenever binding an ephemeral dual-stack `[::]:0` socket. That probe exists solely to avoid macOS's dual-stack ephemeral port collision bug (`bind.rs:131-140`), yet it adds an extra socket round-trip on Linux and Windows and breaks `[::]:0` binds in environments where `AF_INET` itself is unavailable (e.g., IPv4-stripped kernels or seccomp sandboxes blocking `AF_INET`).
- **IPv4 literals bypass Apple NAT64/DNS64 synthesis (`rs/moq-tokio/src/resolve.rs:222-233`)**: `Candidates::resolve()` short-circuits `url::Host::Ipv4(ip)` (and IPv4 strings in `url::Host::Domain`) straight to `Self::fixed([ip])` without calling `getaddrinfo`. On Apple iOS/macOS IPv6-only NAT64 networks (required by App Store IPv6-only review), `getaddrinfo` without `AI_NUMERICHOST` synthesizes the `Pref64::` IPv6 address for an IPv4 literal; bypassing it makes IPv4 literals fail with `ENETUNREACH`.
- **WebRTC client media socket hardcodes IPv4 (`rs/moq-webrtc/src/session.rs:1058-1064,1104-1118`)**: `bind_udp()` binds `UdpSocket::bind(("0.0.0.0", 0))`, breaking all IPv6 ICE candidates and IPv6-only networks. Note that `advertised_candidates(&[], local_addr)` currently emits only a single loopback address matching `local_addr`'s family (`127.0.0.1` or `[::1]`), and ICE pairs candidates by address family (`rs/moq-webrtc/src/ice/mod.rs:13-16`).

Implementation:
1. **IPv4 fallback for default unspecified client bind (`rs/moq-tokio/src/connect.rs`, `rs/moq-tokio/src/quic/backend.rs`)**:
   - Distinguish an omitted/default bind from an explicit user-configured `--connect-bind [::]:0`.
   - When the default `"[::]:0"` bind fails because IPv6 is unavailable on the host (`io::ErrorKind::AddrNotAvailable`, `Unsupported`, or `EAFNOSUPPORT`/`EPROTONOSUPPORT`), fall back once to `0.0.0.0:0`, log at `debug`, and **update `Bind.socket` to `Socket::Udp(0.0.0.0:0)`** so `Candidates::with_local`, `Client::rebind()` (`backend.rs:456-458`), and `fresh_port()` all stay in IPv4 instead of converting back to `[::]:0` via `in_family()` and failing. Keep explicit user-supplied `--connect-bind` failures fatal.
2. **Scope and harden `kuic-sock::bind::bind_socket` (`rs/kuic-sock/src/bind.rs:141-159`)**:
   - Gate the ephemeral IPv4 collision probe to `#[cfg(target_vendor = "apple")]` and fall back directly to `socket.bind(&addr.into())` whenever creating or binding the `AF_INET` probe fails because IPv4 is unavailable.
3. **Preserve NAT64 synthesis for IPv4 literals on Apple targets (`rs/moq-tokio/src/resolve.rs:222-233`)**:
   - On `#[cfg(target_vendor = "apple")]`, route non-loopback `url::Host::Ipv4(ip)` (and parsed IPv4 literals in `Host::Domain`) through the `Lookup::Full` `getaddrinfo` query (without `AI_NUMERICHOST`) so Apple's resolver can synthesize `Pref64::` addresses on IPv6-only NAT64 networks while still returning the IPv4 address on dual-stack/IPv4 networks; keep `127.0.0.0/8` and `::1` short-circuited locally so loopback never touches DNS.
4. **Dual-stack WebRTC client socket with per-family host candidates (`rs/moq-webrtc/src/session.rs:1058-1064,1104-1118`)**:
   - Replace `UdpSocket::bind(("0.0.0.0", 0))` with `kuic_sock::bind::udp` binding `[::]:0` (falling back to `0.0.0.0:0` when IPv6 is unavailable), keeping Windows `ignore_icmp_unreachable`.
   - When the bound socket is dual-stack (`kuic_sock::bind::udp_is_dual_stack(&udp)` is `true`), have `bind_udp` / `advertised_candidates` offer a host candidate for **both** address families (`127.0.0.1:<port>` and `[::1]:<port>`) so ICE forms candidate pairs with both IPv4-only and IPv6 WHIP/WHEP peers (keeping single-family loopback when bound to `0.0.0.0:0` or an IPv6-only socket). Verify mapped IPv4-in-IPv6 peer addresses normalize cleanly in `ice::Socket`.
5. **Verification**:
   - Unit tests in `rs/kuic-sock/src/bind.rs`, `rs/moq-tokio/src/resolve.rs`, `rs/moq-tokio/src/quic/backend/test.rs` (including a `Client::rebind()` / `fresh_port()` check after IPv4 fallback), and `rs/moq-webrtc/src/session.rs` (verifying a dual-stack client pairs with both an IPv4-only WHIP/WHEP server and an IPv6 server).
   - Run `just rs check` and targeted nextest suites on Linux and macOS (plus Windows for dual-stack WebRTC client socket verification).

Public API: none (behavior improvement for default binds and resolution). Wire: none.

## Hosts

- macos - verify Apple NAT64 `getaddrinfo` behavior and macOS ephemeral dual-stack port collision avoidance

## Related

- [Route all TCP and UDP listeners through kuic_sock::bind for Windows dual-stack parity](/quest/0.22.0/unify-dual-stack-socket-binds.md) - unifies remaining raw listeners onto `kuic_sock::bind`
- [Harden Windows UDP offloads, DF fallback, and malformed-packet handling in kuic-sock](/quest/0.22.0/kuic-sock-windows-udp-hardening.md) - companion `kuic-sock` Windows fixes
