# [M] kuic's client migrates to a server's preferred address

## Goal

A kuic client that receives a `preferred_address` transport parameter
validates the address once the handshake is confirmed and moves the
connection to it, as RFC 9000 section 9.6 recommends, so a relay that
handshakes on an anycast address and advertises its unicast one
(`--listen-preferred-v4`/`-v6`) gets native clients to follow, not only
browsers, and multipath clients can rely on `preferred_address` for
cross-family paths (such as IPv6-only cellular alongside IPv4 Wi-Fi).

## Plan

Found by [the QUIC Interop Runner quest](https://github.com/moq-dev/moq/pull/8708):
kuic stores the preferred address's connection ID and reset token
(`set_peer_params` in `rs/kuic/src/connection/handshake.rs`) and never uses
them, while the `listen.rs` docs claimed this crate migrates.

- After handshake confirmation, if the peer sent a preferred address of the
  local socket's family, probe it with
  `PATH_CHALLENGE` on the preferred address's connection ID (sequence 1), and
  switch the path on `PATH_RESPONSE`. Keep the original path if validation
  fails, and never migrate a connection the application already closed.
  `disable_active_migration` does not stop this (RFC 9000 section 18.2): it
  only bars moving off the handshake address.
- Cover it on the seeded sim: the switch, a validation that times out, a
  switch when the peer also disabled active migration, and a preferred
  address of the other family.
- The QUIC Interop Runner cannot show it yet: of the pinned peers, only
  ngtcp2's server serves `connectionmigration`, and it fails the case
  against every client on <https://interop.seemann.io>. Leave the `known`
  entry in `test/quic-interop/cases.toml` until a pinned peer's server
  passes it with other clients, then drop it (and drop its stale
  `quest/0.24/quic-preferred-address.md` reference).

Not here: serving the runner's server-role `connectionmigration`, which needs
a second socket on one driver endpoint; nothing in MoQ needs that yet.

Public API: none. Wire: none.

## Related

- [QUIC multipath for production](/quest/0.23.x/quic-multipath/README.md) - where extra paths of the other address family reach a relay advertising `preferred_address`
