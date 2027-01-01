# [M] moq-tokio and moq publish open extra paths on Linux

## Goal

A `moq-tokio` client on Linux whose `[quic]` config sets `max_paths` opens a
path per configured interface, each with a role (`available` or `backup`), from
its single UDP socket. A session handle opens, closes, and re-roles paths at
run time and reports each path's lifecycle state and stats alongside session
totals. `moq publish` from a host with two links keeps publishing when its
sending link is cut, with no redial. On platforms without path routing support
yet, a client configured to open an extra path refuses to start.

## Plan

Split from the original `[L]` `paths-linux.md` once
[relay-accept](/quest/0.23.x/quic-multipath/relay-accept.md) wires server-side
`max_paths`.

Recommended:

- **Single socket with per-packet egress interface**: route each packet through
  the interface index in `IP_PKTINFO` / `IPV6_PKTINFO` via
  `kuic_sock::udp::Transmit::interface_index`, mapped from
  `kuic::Transmit::local`. This keeps one socket (which relay cluster dials
  already share) and needs no root/capability, unlike `SO_BINDTODEVICE`. First
  confirm in a Linux network-namespace test that the kernel honors
  `IP_PKTINFO`/`IPV6_PKTINFO` `ifindex` for the egress routing lookup.
- **Config & CLI**: nest typed fields under `[quic]` (an interface name and a
  role per entry, not `name=role` strings, per `AGENTS.md`), and expose
  matching flags on `moq publish`. Refuse startup if the platform cannot honor
  configured extra paths. If
  [quic-realtime](/quest/0.23.x/quic-realtime.md) has already landed (adding
  `kongest::Factory::receive_timestamps` and `Gcc`/`Scream`) while
  [receive-ts](/quest/0.23.x/quic-multipath/receive-ts.md) has not yet landed,
  skip auto-enabling `receive_timestamps` on a client with `max_paths > 0` so
  `Endpoint::connect` does not reject the config (removed by `receive-ts.md`
  once landed).
- **Session handle & stats**: namespace the Rust network-path API in
  `moq-tokio` so it cannot be confused with `moq-net`'s broadcast `Path`. Follow
  `kuic::path`'s lifecycle enum from `#14764`, allow opening/closing/re-roling
  paths at run time, and expose per-path stats beside session totals. Keep the
  underlying local-path abstraction ready for socket-per-path platforms
  ([android](/quest/0.23.x/quic-multipath/android.md),
  [ios](/quest/0.23.x/quic-multipath/ios.md)).
- **Target addressing**: every path reaches the relay that holds the
  connection. Extra paths go to the exact remote address the handshake reached,
  never a fresh DNS lookup. An interface of the other address family gets a
  path only to the relay's `preferred_address` of that family
  (`listen.preferred_v4`/`preferred_v6`); if none was advertised, it opens no
  path and reports why in its path state.
- **Linux network-namespace harness** (links shaped with bufferbloat, not
  random loss):
  - Publisher and relay joined by two links (`moq publish` -> `moq-relay`): the
    second path validates; cutting the sending link leaves the subscriber's gap
    within a few probe timeouts with `connects() == 1` (no redial). Report the
    gap.
  - A `backup`-role link carries almost nothing (only keep-alive PINGs) until
    the `available` path dies.
  - A relay without `max_paths` leaves the client on one path.
  - Same failover test against an `io_uring` relay.
  - Two relays behind one address with `[listen.lb.forward]` keep a path that
    lands on the wrong relay alive.
  - An IPv6-only second link opens its path through the relay's
    `preferred_address`.

Public API: strictly semver-additive in `moq-tokio` and `moq-cli` (`moq
publish`). Wire: none.

## Hosts

- linux - `IP_PKTINFO` routing and the network-namespace tests are Linux-only

## Required

- [Relays accept QUIC multipath on tokio and io_uring](/quest/0.23.x/quic-multipath/relay-accept.md) - relays that negotiate multipath and accept extra paths

## Related

- [Receive timestamps over multipath](/quest/0.23.x/quic-multipath/receive-ts.md) - lifts the client `max_paths` + `receive_timestamps` guard
- [kuic's client migrates to a server's preferred address](/quest/0.23.x/quic-multipath/preferred-address.md) - preferred-address handling on the client
- [moq-uring relays support preferred_address and QUIC-LB forwarding](/quest/0.23.x/quic-multipath/uring-routing.md) - enables `lb.forward` and `preferred_address` tests on `io_uring` relays too
