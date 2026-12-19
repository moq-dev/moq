# [L] kuic servers answer a preferred address from that address

## Goal

A kuic server on a wildcard bind that advertises `preferred_address`
(moq-relay's `preferred_v4`/`preferred_v6`) sends its PATH_RESPONSE to a
client probing the preferred address, and every later packet of a connection
that moved there, from the preferred address as the source IP. RFC 9000
section 9.6 validation then succeeds and the connection leaves the shared
handshake address. A migration whose validation fails keeps sending from the
original local address, as it keeps the original remote.

Not here: the client side, which
[kuic's client migrates to a server's preferred address](/quest/m4/quic-preferred-address.md)
owns, and multipath paths, whose datagrams already carry their local IP.

## Plan

Imported 2026-12-17 from [#12174](https://github.com/moq-dev/moq/issues/12174),
which reproduces it with moq-relay 0.22.0 (`bind = "0.0.0.0:24443"`,
`preferred_v4 = "127.0.0.2:24443"`) and Chrome: 30 failed validations, and
`strace -e sendmsg` shows every reply with `IP_PKTINFO ipi_spec_dst=127.0.0.1`.
Verified on `main`:

- `DatagramConnectionEvent` (`rs/kuic/src/shared.rs`) has no local IP. Only
  multipath `PathDatagram`s carry `local_ip`, so path 0 drops the
  `IP_PKTINFO` destination of every packet after the first
  (`rs/kuic/src/endpoint.rs`, `Found::Connection(ch, PathId::ZERO)`).
- Path 0's local IP is set once at creation
  (`R::set_local_ip(&mut this, R::ZERO, local_ip)` in
  `rs/kuic/src/connection/mod.rs`), and every `Transmit` takes
  `R::local(self, path)`, including the off-path PATH_RESPONSE built from
  `responses.pop_off_path(..)`.
- A path is identified by its remote alone. `PathResponses::pop_off_path`
  (`rs/kuic/src/connection/paths.rs`) treats a challenge as off-path only
  when its remote differs, and the migration guard in `rs/kuic/src/connection/mod.rs`
  (`remote != self.paths[path].data.remote && !is_probing_packet ...`) calls
  `migrate()` only on a new remote, which replaces only the remote. A client
  that probes the preferred address from its handshake socket, as RFC 9000
  allows and the planned kuic client will, keeps its remote, so the server
  answers on path 0 from the handshake IP and never moves. Chrome probes from
  a new socket, which the off-path half covers.

Steps:

1. Carry each arrival's local IP in `DatagramConnectionEvent`, so path 0
   and multipath read it from one field (`PathDatagram` keeps only its path).
2. Identify path 0's address by the remote and the local IP together. A
   PATH_CHALLENGE arriving on a different local IP, with the same remote or a
   new one, is off-path: queue its response with both addresses and send it
   from the local IP that received the challenge. A probe alone leaves the
   active path unchanged.
3. Migrate on the newest non-probing packet that arrives on a different
   address pair, including a new local IP under an unchanged remote, moving
   path 0's local IP with its remote in `migrate()`. Keep the previous pair in
   `prev` and restore both when validation fails. Only a server that permits
   migration migrates: a client's drop guard keeps comparing the remote alone
   and ignores a local-IP change, so it never reaches `migrate`'s server-only
   branch (which panics for clients). An arrival with no local IP (no
   `IP_PKTINFO`) matches path 0's, so it never triggers migration.
4. Tests in `rs/kuic/src/tests/` on a wildcard-bound server. The existing
   `preferred_address()` test only checks the handshake completes, so extend
   it, or `endpoint_paths.rs`'s `server_pair(.., preferred)`, to deliver
   client datagrams addressed to the preferred address with that address as
   their local IP. kuic's client does not probe preferred addresses yet, so
   drive the probe from the test, in two variants: from the client's
   handshake address (unchanged remote) and from a new one. In each, the
   PATH_RESPONSE leaves from the preferred IP, the probe alone moves nothing,
   later traffic after a non-probing packet leaves from the preferred IP, and
   a validation that fails returns to the handshake address pair. Each must
   fail on `main`.
5. Measure under `rs/kuic/AGENTS.md`'s Performance rule
   (`nix develop --command just bench-kuic count`), since step 1 touches the
   per-packet receive path, and record the rows under `## Validation`.
6. Real surface: rerun the issue's moq-relay and Chrome repro. Chrome's
   net-log shows the preferred address validated, and `strace -e sendmsg`
   shows replies leaving from `127.0.0.2`.
7. List the change in `rs/kuic/README.md`'s carried changes with its quinn
   upstream status.

Public API: none. Wire: none.

## Hosts

- linux - `just bench-kuic count` runs on x86-64 Linux, and the repro needs `IP_PKTINFO`
- x86_64 - `just bench-kuic count` runs on x86-64 Linux

## Closes

- [#12174](https://github.com/moq-dev/moq/issues/12174)

## Related

- [kuic's client migrates to a server's preferred address](/quest/m4/quic-preferred-address.md) - the client half, left untouched here; it probes from its handshake socket, which step 2's unchanged-remote case serves
