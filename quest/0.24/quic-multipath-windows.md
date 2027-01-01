# [M] A Windows client opens extra paths

## Goal

A `moq-tokio` (and `moq-ffi` / `moq publish`) client on Windows opens a path
per configured interface, as it does on Linux, so a Windows host on Wi-Fi and
Ethernet keeps its session when one link drops. Until then a Windows client
configured to open an extra path refuses to start.

## Plan

Decided 2026-11-26 (`/quest-plan` via kixel-ai/kixel.ai) and reaffirmed
2026-12-31 (maintainer, `/quest-plan`): ✅ defer macOS and Windows desktop
multipath to `0.24` so `0.23.x` focuses on Linux contribution, relays, and
mobile (rejected: including Windows in `0.23.x`).

Recommended:

- `kuic_sock::udp`'s Windows send path already writes `IN_PKTINFO` /
  `IN6_PKTINFO`. Confirm whether Windows honors `ipi_ifindex` / `ipi6_ifindex`
  on a send to route out the chosen interface; if it does not, bind a socket
  per path with `IP_UNICAST_IF` / `IPV6_UNICAST_IF` using `moq-tokio`'s opaque
  `path::Local` multi-socket dispatch.
- Lift the Windows startup refusal in `moq-tokio`'s config and test on a
  Windows host with two real interfaces: the second path validates, and
  disabling the sending interface keeps the original connection open
  (`connects() == 1`) with a bounded gap.

Public API: none (lifts the Windows refusal on existing multipath config).
Wire: none.

## Hosts

- windows - verification requires two real interfaces on Windows

## Required

- [moq-tokio and moq publish open extra paths on Linux](/quest/0.23.x/quic-multipath/client-linux.md) - the session handle and config this enables on Windows

## Related

- [QUIC multipath for production](/quest/0.23.x/quic-multipath/README.md) - the production multipath plan
