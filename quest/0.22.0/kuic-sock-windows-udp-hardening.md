# [M] Harden Windows UDP offloads, DF fallback, and malformed-packet handling in kuic-sock

## Goal

Bring `kuic-sock`'s Windows UDP backend to parity with its Unix backend so QUIC endpoints on Windows survive VPN/virtual-NIC GSO rejections, Wine/Proton or restricted Winsock providers lacking `IP_DONTFRAGMENT`/`IPV6_DONTFRAG`, and hostile source-port-0 or unrecognized-family packets, while eliminating the 64x wasted receive buffer allocation from inactive URO/GRO.

Non-goals: Windows `RIO` (Registered I/O) or `io_uring`-equivalent Windows backends, changing the Unix `kuic-sock` backend, or altering `kuic`'s GRO arrival timestamp API (tracked in [kuic-gro-arrival](/quest/0.23/kuic-gro-arrival.md)).

## Plan

Verified state on `main`:
- **No runtime GSO/USO fallback (`rs/kuic-sock/src/udp/windows.rs:123,131-133,361-378,489-503`)**: `max_gso_segments` probes `UDP_SEND_MSG_SIZE` once during `UdpSocketState::new()`, returns `512`, and stores it in `AtomicUsize`, which is never updated again. `try_send()` delegates to `send()`, which pushes `UDP_SEND_MSG_SIZE` onto `WSASendMsg` with no fallback to individual datagrams or lowering `max_gso_segments` to `1` when a virtual/VPN/TAP driver rejects a coalesced send (`WSAEINVAL`/`WSAEOPNOTSUPP`), unlike `rs/kuic-sock/src/udp/unix.rs:344-400`.
- **64x oversized receive buffers with inactive URO (`rs/kuic-sock/src/udp/windows.rs:236-245,278-281`, `rs/moq-tokio/src/quic/driver/runtime/tokio.rs:61`)**: `gro_segments()` unconditionally returns `64` and `recv()` decodes `UDP_COALESCED_INFO`, yet `UdpSocketState::new()` never sets `UDP_RECV_MAX_COALESCED_SIZE`. Every Windows QUIC endpoint therefore allocates 64x receive buffers while URO stays off and the `UDP_COALESCED_INFO` decode path stays dead.
- **Hard failure on `IP_DONTFRAGMENT` / `IPV6_DONTFRAG` (`rs/kuic-sock/src/udp/windows.rs:94,109,286-288`)**: Both `setsockopt` calls propagate errors via `?` and `may_fragment()` unconditionally returns `false`. On restricted Winsock providers or Wine/Proton, `WSAENOPROTOOPT`/`WSAEOPNOTSUPP` fails endpoint creation outright instead of degrading to `may_fragment = true` (whereas `IP_RECVECN`/`IPV6_RECVECN` at `windows.rs:98,113` and `unix.rs:88-99,144` already degrade cleanly).
- **Hostile packet panic and missing port-0 drop (`rs/kuic-sock/src/udp/windows.rs:245-253`)**: `recv()` calls `addr.unwrap()` instead of returning an error on an unsupported address family (unlike `unix.rs:623`), and omits `unix.rs:624`'s source-port-0 drop (`let len = if addr.port() == 0 { 0 } else { len };`), exposing `kuic` to malformed zero-port packets on Windows.

Implementation:
1. **Runtime GSO/USO degradation (`rs/kuic-sock/src/udp/windows.rs`)**:
   - Mirror `rs/kuic-sock/src/udp/unix.rs:380-400` in `try_send()`: when `transmit.effective_segment_size().is_some()` and `WSASendMsg` fails with an offload-rejection Winsock error (`WSAEINVAL`, `WSAEOPNOTSUPP`, `WSAENOPROTOOPT`), resend the payload as individual datagrams split by `segment_size` (preserving `src_ip` and ECN), and lower `self.max_gso_segments` to `1` (logging once) **only after the first individual datagram succeeds** so an unrelated `WSAEINVAL` (such as a stale `src_ip` after a network change) does not permanently disable offload on that endpoint.
2. **Keep URO disabled and align receive buffers (`rs/kuic-sock/src/udp/windows.rs`)**:
   - Return `1` from `gro_segments()`. This removes the 64x receive-buffer waste without activating the Windows URO path that upstream quinn disables for issue #2041. Defer URO enablement to a benchmarked follow-up that proves `UDP_COALESCED_INFO` is safe on supported providers.
3. **Graceful `IP_DONTFRAGMENT` / `IPV6_DONTFRAG` degradation (`rs/kuic-sock/src/udp/windows.rs`, `rs/moq-tokio/src/quic/driver/endpoint.rs`)**:
   - Track `may_fragment: bool` on `UdpSocketState`. If `IP_DONTFRAGMENT` or `IPV6_DONTFRAG` fails with `WSAENOPROTOOPT` or `WSAEOPNOTSUPP`, log at `debug` and set `may_fragment = true` so endpoint creation succeeds and `kuic` disables PMTUD probing cleanly.
   - Propagate the replacement socket's `may_fragment()` capability through `Rebind::commit` (`rs/moq-tokio/src/quic/driver/endpoint.rs:148-155,200-206`) to update `kuic`'s `allow_mtud`, so rebinding onto a socket that cannot set DF never leaves PMTUD enabled.
4. **Harden `recv()` against port-0 and non-IP addresses (`rs/kuic-sock/src/udp/windows.rs`)**:
   - Replace `addr.unwrap()` with an `io::Error` (`InvalidData`) when `SockAddr::as_socket()` returns `None`.
   - Zero `len` when `addr.port() == 0` (matching `rs/kuic-sock/src/udp/unix.rs:624`) so zero-port packets are discarded safely before reaching QUIC state machines.
5. **Verification**:
   - Add unit tests in `rs/kuic-sock` covering Windows GSO fallback splitting (confirming `max_gso_segments` drops only when individual sends succeed), `may_fragment` degradation, `gro_segments() == 1`, and port-0/invalid-address handling.
   - Run `just rs check` and `cargo nextest run -p kuic-sock -p moq-tokio` on a Windows host.

Public API: none (`UdpSocketState` methods keep identical signatures). Wire: none.

## Hosts

- windows - Winsock `WSASendMsg`/`WSARecvMsg`, `UDP_SEND_MSG_SIZE`, `IP_DONTFRAGMENT`, and the deferred URO follow-up require verification on Windows

## Related

- [kuic's ACK Delay counts from a GRO batch's arrival for every segment](/quest/0.23/kuic-gro-arrival.md) - GRO arrival timestamping across drivers
- [Route all TCP and UDP listeners through kuic_sock::bind for Windows dual-stack parity](/quest/0.22.0/unify-dual-stack-socket-binds.md) - companion Windows socket bind fixes
